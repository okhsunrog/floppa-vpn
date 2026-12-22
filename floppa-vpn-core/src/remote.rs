//! The actor as reached from another process.
//!
//! The other implementation of [`TunnelControl`]: same operations, a socket instead of a channel.
//! Two things make that substitution honest rather than a pretence.
//!
//! **The state is mirrored, not fetched.** `snapshot()` must stay a free local read — the UI calls
//! it on every render — so a background task keeps a `watch` filled by long-polling `state_since`,
//! and every caller reads the mirror. The seq the actor stamps on each publish is what makes that
//! exact within one run of it: the poll asks for anything newer than what the mirror holds, so
//! nothing is missed and nothing is replayed, and a reconnect after the socket drops resumes from
//! the same place. Across runs the seq means nothing — a restarted process counts from one again —
//! so every answer names the run it came from, and a run the mirror has not seen before is adopted
//! rather than compared. That is the ordinary path after Android restarts the service.
//!
//! **Unreachable is not down.** Whatever this cannot ask, it does not answer for: while the socket
//! is not there the mirror keeps the last state it saw, and until the first answer ever arrives it
//! says `Unknown`. Turning a failed connection into "disconnected" is the one thing that must
//! never happen here — it is the same mistake the decision table spends `World::Dark` avoiding,
//! one layer up.

use super::rpc::{SOCKET_NAME, STATE_POLL_DEADLINE, VpnRpcClient};
use crate::actor::handle::{IntentRequest, TunnelControl};
use crate::actor::types::{
    CycleOutcome, IntentAccepted, IntentEpoch, IntentError, Link, SystemVpnMode, TunnelState,
};
use crate::protocol::Protocol;
use crate::settings::{Settings, SettingsFault, SettingsState};
use crate::store::ConfigError;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio_util::codec::length_delimited::LengthDelimitedCodec;
use tracing::{debug, info, warn};

/// How long to wait before reconnecting to a socket that is not answering.
///
/// The process on the other end is a service the system may be restarting; retrying in a tight
/// loop would achieve nothing but a busy log.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);

/// Bound on an ordinary call. Long enough for the actor to do real work behind it, short enough
/// that a wedged peer does not hold a UI action forever.
const CALL_DEADLINE: Duration = Duration::from_secs(20);

/// Bound on `await_cycle`, which is held open for as long as a connect cycle takes.
///
/// It used to be justified as "the actor's own budgets end a cycle; this only has to outlast
/// them", and that stopped being true when a cycle with no network to run on started parking
/// instead of spending its budget. So this is no longer an upper bound on anything — it is just
/// how long a caller is willing to hold a socket open, and outliving it is reported as
/// [`IntentError::CycleStillRunning`] rather than as a failure.
const CYCLE_DEADLINE: Duration = Duration::from_secs(300);

/// Whatever is needed to make the process holding the actor exist, and to be allowed to talk to it.
///
/// On Android that is the VPN service: it has to be running for the socket to be there at all, and
/// the consent dialog can only be shown from an activity in this process. On a future desktop
/// split it would be starting a privileged helper. The remote handle knows it has a socket to
/// connect to; how that socket comes to exist is not its business.
#[async_trait::async_trait]
pub trait TunnelProcess: Send + Sync {
    /// Make sure the process holding the actor is running, before a call that needs it to be.
    ///
    /// Called before an intent that asks for a tunnel — never before a read. It is allowed to be
    /// slow and allowed to fail; a failure is reported as [`IntentError::ActorGone`], which is what
    /// "there is nobody to ask" means to every caller.
    async fn ensure_running(&self) -> Result<(), String>;
}

/// Why a call to the process holding the actor could not be made, or did not come back.
///
/// Two kinds because they ask for different things from a person. Being refused the socket with
/// "permission denied" means the service is there and running and this user may not use it — on a
/// machine where the user *was* added to the `floppa` group, almost always a login session that
/// started before that and so does not carry the group yet. Everything else (no socket, nothing
/// listening, a connection that dropped, a peer that would not answer) is "could not be reached",
/// which is what every caller already reported.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CallFailure {
    /// `connect` failed with `EACCES`/`EPERM`. The service may well be running and connected.
    #[error("this user may not use the tunnel service ({detail})")]
    NotPermitted { detail: String },
    /// Anything else: no socket, nothing listening on it, or a transport that failed.
    #[error("{detail}")]
    Unreachable { detail: String },
}

impl CallFailure {
    /// Read a failed `connect` on the socket. The one classification, shared with
    /// [`client_mode`](crate::client_mode)'s startup probe so the two cannot disagree about what
    /// "refused" means.
    pub(crate) fn from_connect(socket_path: &std::path::Path, e: std::io::Error) -> Self {
        match crate::client_mode::from_connect_error(socket_path, e) {
            crate::client_mode::ServiceAccess::Forbidden { detail } => {
                Self::NotPermitted { detail }
            }
            _ => Self::Unreachable {
                detail: format!(
                    "cannot reach the tunnel process at {}",
                    socket_path.display()
                ),
            },
        }
    }
}

impl From<CallFailure> for SettingsFault {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::NotPermitted { .. } => Self::NotPermitted,
            CallFailure::Unreachable { .. } => Self::Unavailable,
        }
    }
}

impl From<CallFailure> for IntentError {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::NotPermitted { .. } => Self::NotPermitted,
            CallFailure::Unreachable { .. } => Self::ActorGone,
        }
    }
}

impl From<CallFailure> for ConfigError {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::NotPermitted { .. } => Self::NotPermitted,
            CallFailure::Unreachable { .. } => Self::ActorGone,
        }
    }
}

pub struct RemoteActor {
    reports: std::sync::atomic::AtomicBool,
    client: Mutex<Option<VpnRpcClient>>,
    socket_path: PathBuf,
    state: watch::Receiver<TunnelState>,
    process: Arc<dyn TunnelProcess>,
}

impl RemoteActor {
    /// Connect to the actor in another process and start mirroring its state.
    ///
    /// Returns immediately: the mirror starts at [`TunnelState::initial`], whose phase is
    /// `Unknown` rather than `Disconnected` precisely because nothing has been observed yet.
    pub fn new(
        dir: &std::path::Path,
        process: Arc<dyn TunnelProcess>,
        spawn: &crate::actor::Spawn,
    ) -> Arc<Self> {
        let socket_path = dir.join(SOCKET_NAME);
        let (state_tx, state_rx) = watch::channel(TunnelState::initial());
        let remote = Arc::new(Self {
            client: Mutex::new(None),
            reports: Default::default(),
            socket_path,
            state: state_rx,
            process,
        });
        spawn(Box::pin(mirror(remote.clone(), state_tx)));
        remote
    }

    /// The connection, opened if it is not already open.
    ///
    /// Cached because tarpc multiplexes: the mirror's long poll and a user's Connect share one
    /// connection quite happily, and opening a second would only double what has to be noticed
    /// when the peer goes away.
    async fn client(&self) -> Result<VpnRpcClient, CallFailure> {
        let mut guard = self.client.lock().await;
        if let Some(client) = guard.as_ref() {
            return Ok(client.clone());
        }
        let stream = tokio::net::UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| CallFailure::from_connect(&self.socket_path, e))?;
        let framed = LengthDelimitedCodec::builder().new_framed(stream);
        let transport = tarpc::serde_transport::new(framed, tokio_serde::formats::Json::default());
        let client = VpnRpcClient::new(tarpc::client::Config::default(), transport).spawn();
        // Validate each new connection before caching it or issuing a mutation.
        // The mirror alone cannot guard a command racing its first state poll.
        let published = tokio::time::timeout(
            crate::client_mode::PROBE_DEADLINE,
            client.state_since(Self::deadline(crate::client_mode::PROBE_DEADLINE), 0, 0),
        )
        .await
        .map_err(|_| CallFailure::Unreachable {
            detail: "the tunnel service did not answer in time".to_owned(),
        })?
        .map_err(|e| CallFailure::Unreachable {
            detail: format!("cannot identify the tunnel service: {e}"),
        })?;
        if published.protocol != super::rpc::PROTOCOL_VERSION {
            return Err(CallFailure::Unreachable {
                detail: format!(
                    "the tunnel service speaks protocol {} and this build speaks {}; restart the tunnel service",
                    published.protocol,
                    super::rpc::PROTOCOL_VERSION,
                ),
            });
        }
        debug!("opened a connection to the tunnel process");
        self.reports.store(
            published.foldfin_reports,
            std::sync::atomic::Ordering::Release,
        );
        *guard = Some(client.clone());
        Ok(client)
    }

    async fn check_reports(&self) -> Result<(), String> {
        self.client().await.map_err(|e| e.to_string())?;
        if self.reports.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            Err("Upgrade the tunnel service for Foldfin diagnostics".into())
        }
    }
    async fn drop_client(&self) {
        *self.client.lock().await = None;
    }

    fn deadline(timeout: Duration) -> tarpc::context::Context {
        let mut ctx = tarpc::context::current();
        ctx.deadline = std::time::Instant::now() + timeout;
        ctx
    }

    /// Run one call, dropping the connection if the transport failed so the next one reconnects.
    ///
    /// A transport failure says nothing about what the actor did or did not do — the call may well
    /// have been executed — which is why nothing here retries. The caller is told it could not be
    /// asked, and the mirror tells it what actually happened a moment later.
    async fn call<T, F, Fut>(&self, what: &str, run: F) -> Result<T, CallFailure>
    where
        F: FnOnce(VpnRpcClient) -> Fut,
        Fut: std::future::Future<Output = Result<T, tarpc::client::RpcError>>,
    {
        let client = self.client().await?;
        match run(client).await {
            Ok(value) => Ok(value),
            Err(e) => {
                self.drop_client().await;
                warn!("{what} could not be delivered to the tunnel process: {e}");
                Err(CallFailure::Unreachable {
                    detail: format!("{what}: {e}"),
                })
            }
        }
    }

    /// Whether the machine reconnects its tunnel on boot. `false` when it cannot be asked.
    pub async fn resume_on_boot(&self) -> bool {
        self.call("resume_on_boot", |client| async move {
            client
                .resume_on_boot(RemoteActor::deadline(CALL_DEADLINE))
                .await
        })
        .await
        .unwrap_or(false)
    }

    /// Turn reconnecting on boot on or off.
    pub async fn set_resume_on_boot(&self, enabled: bool) -> Result<(), crate::rpc::SessionError> {
        self.call("set_resume_on_boot", |client| async move {
            client
                .set_resume_on_boot(RemoteActor::deadline(CALL_DEADLINE), enabled)
                .await
        })
        .await
        .map_err(|failure| crate::rpc::SessionError::Failed {
            detail: failure.to_string(),
        })?
    }

    /// Read last-successful settings without starting the tunnel.
    pub async fn saved_intent(
        &self,
    ) -> Result<Option<crate::actor::handle::IntentRequest>, IntentError> {
        self.call("saved_intent", |client| async move {
            client
                .saved_intent(RemoteActor::deadline(CALL_DEADLINE))
                .await
        })
        .await
        .map_err(IntentError::from)
    }

    /// Ask the process holding the actor to bring back whatever it last had up.
    ///
    /// `Ok(None)` is "nothing has ever connected there", which is an answer and not a failure.
    ///
    /// Inherent rather than part of [`TunnelControl`] for the same reason as
    /// [`set_session`](Self::set_session): a local actor has no equivalent. The request only means
    /// anything to a process that outlived the tunnel it is being asked about.
    pub async fn resume(&self) -> Result<Option<IntentAccepted>, IntentError> {
        self.call("resume", |client| async move {
            client.resume(RemoteActor::deadline(CALL_DEADLINE)).await
        })
        .await
        .map_err(IntentError::from)?
    }

    /// Hand the credentials this device talks to the server with over to the process holding the
    /// actor, or take them away with `None`.
    ///
    /// An inherent method and not part of [`TunnelControl`], because it is not about the tunnel.
    /// The actor neither reads this nor is affected by it; what is on the other end is a process
    /// that can keep a secret at rest where an unprivileged client cannot, and that has to be able
    /// to reach the server when nobody is logged in.
    ///
    /// The payload is opaque on the way through — see [`VpnRpc::set_session`](crate::rpc::VpnRpc).
    pub async fn set_session(
        &self,
        session: Option<String>,
    ) -> Result<(), crate::rpc::SessionError> {
        self.call("set_session", |client| async move {
            client
                .set_session(RemoteActor::deadline(CALL_DEADLINE), session)
                .await
        })
        .await
        // A transport failure is not a refusal: nothing looked at the session, and the caller's
        // only sensible move — try again later — is the same one a failed write asks for.
        .map_err(|failure| crate::rpc::SessionError::Failed {
            detail: failure.to_string(),
        })?
    }
}

/// Keep the mirror filled, forever.
///
/// Reconnects on its own: the process holding the actor is a service the system starts and stops,
/// so its socket coming and going is ordinary, not exceptional. What must never happen is this
/// task ending — the mirror would then quietly freeze at whatever it last saw.
async fn mirror(remote: Arc<RemoteActor>, state_tx: watch::Sender<TunnelState>) {
    // What run of the actor the mirror is following, and how far into it. `NO_BOOT` is "none yet",
    // which every real run differs from — so the first answer is adopted whatever its seq.
    const NO_BOOT: u64 = 0;
    let mut following = NO_BOOT;
    // Whether the last attempt was refused the socket, so the refusal is logged once when it
    // starts rather than every half second for as long as it lasts.
    let mut refused = false;

    loop {
        let seq = state_tx.borrow().seq;
        let asked = remote
            .call("state_since", |client| async move {
                client
                    .state_since(RemoteActor::deadline(STATE_POLL_DEADLINE), following, seq)
                    .await
            })
            .await;

        match asked {
            Ok(published) if published.protocol != super::rpc::PROTOCOL_VERSION => {
                // Not a state to mirror. A build that speaks a different version of this wire may
                // mean something else by the very fields being read, so adopting what it says is
                // worse than holding what we have — which, being the last thing a peer we *could*
                // talk to said, is the honest answer until one comes back.
                //
                // The ordinary cause is an update that replaced the binaries while the service
                // kept running the old one, so this keeps polling rather than giving up: whoever
                // restarts it is answered on the next pass.
                warn!(
                    theirs = published.protocol,
                    ours = super::rpc::PROTOCOL_VERSION,
                    "the tunnel service speaks a different protocol version; restart it to pick up \
                     the installed build"
                );
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
            Ok(published) => {
                refused = false;
                if published.boot != following {
                    // A different run of the actor: its sequence starts again, so everything the
                    // mirror knows is from a process that is over. Adopt what it says rather than
                    // comparing numbers that are no longer comparable — this is the ordinary path
                    // after the system restarts the service, not an exceptional one.
                    info!(
                        was = following,
                        now = published.boot,
                        "following a new run of the tunnel actor"
                    );
                    following = published.boot;
                    let _ = state_tx.send(published.state);
                } else if published.state.seq > seq {
                    // Strictly newer only: the hold expiring answers with the state we already
                    // have, and republishing it would wake every listener for nothing.
                    let _ = state_tx.send(published.state);
                }
            }
            Err(CallFailure::NotPermitted { detail }) => {
                if !refused {
                    warn!(
                        socket = %remote.socket_path.display(),
                        "the tunnel service refused this user ({detail}). Only members of the \
                         `floppa` group may use it, and a login session started before the user \
                         was added does not have the group yet: log out and back in, or reboot"
                    );
                    refused = true;
                }
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
            Err(_) => {
                // The last state stands. It is what was true when we could still ask, and calling
                // it "disconnected" because a socket is missing is exactly the inference this
                // whole design refuses to make.
                tokio::time::sleep(RECONNECT_DELAY).await;
            }
        }
    }
}

#[async_trait::async_trait]
impl TunnelControl for RemoteActor {
    async fn get_settings(&self) -> Result<SettingsState, SettingsFault> {
        self.process
            .ensure_running()
            .await
            .map_err(|_| SettingsFault::Unavailable)?;
        self.call("get_settings", |client| async move {
            client.get_settings(Self::deadline(CALL_DEADLINE)).await
        })
        .await
        .map_err(SettingsFault::from)?
    }
    async fn update_settings(
        &self,
        expected_revision: u32,
        settings: Settings,
    ) -> Result<SettingsState, SettingsFault> {
        self.process
            .ensure_running()
            .await
            .map_err(|_| SettingsFault::Unavailable)?;
        self.call("update_settings", |client| async move {
            client
                .update_settings(Self::deadline(CALL_DEADLINE), expected_revision, settings)
                .await
        })
        .await
        .map_err(SettingsFault::from)?
    }

    fn snapshot(&self) -> TunnelState {
        self.state.borrow().clone()
    }

    fn states(&self) -> watch::Receiver<TunnelState> {
        self.state.clone()
    }

    async fn set_intent(&self, intent: IntentRequest) -> Result<IntentAccepted, IntentError> {
        // Only an intent that wants a tunnel needs the process to exist; a Down is meaningless
        // when there is nothing running, and starting a service to hear that would be absurd.
        if !matches!(intent, IntentRequest::Down) {
            self.process.ensure_running().await.map_err(|e| {
                warn!("the tunnel process could not be started: {e}");
                IntentError::ActorGone
            })?;
        }
        self.call("set_intent", |client| async move {
            client
                .set_intent(RemoteActor::deadline(CALL_DEADLINE), intent)
                .await
        })
        .await
        .map_err(IntentError::from)?
    }

    /// The one call whose deadline is not a failure.
    ///
    /// It does not go through [`call`](Self::call), and the reason is that call's error path: it
    /// drops the client, on the assumption that a call which did not come back means a transport
    /// worth rebuilding. That is right for every other method and wrong for this one — a cycle
    /// parked on a device with no network simply has not ended, the socket underneath is perfectly
    /// healthy, and bouncing it every five minutes for the length of an outage would be busywork
    /// on top of a misdiagnosis.
    ///
    /// This is also the only place the distinction *can* be drawn. The tarpc error exists here and
    /// nowhere above, so a `DeadlineExceeded` collapsed into `ActorGone` here is indistinguishable
    /// from a genuinely dead actor for every caller — and making that one visible was a deliberate
    /// fix, so it must not be swallowed on the way out either.
    async fn await_cycle(&self, epoch: IntentEpoch) -> Result<CycleOutcome, IntentError> {
        let client = self.client().await.map_err(IntentError::from)?;
        match client
            .await_cycle(RemoteActor::deadline(CYCLE_DEADLINE), epoch)
            .await
        {
            Ok(outcome) => outcome,
            Err(tarpc::client::RpcError::DeadlineExceeded) => {
                debug!("the cycle outlasted the wait for it; it is still running");
                Err(IntentError::CycleStillRunning)
            }
            Err(e) => {
                self.drop_client().await;
                warn!("await_cycle could not be delivered to the tunnel process: {e}");
                Err(IntentError::ActorGone)
            }
        }
    }

    async fn foldfin_token(&self) -> Result<Option<String>, ConfigError> {
        self.call("foldfin_token", |client| async move {
            client
                .foldfin_token(RemoteActor::deadline(CALL_DEADLINE))
                .await
        })
        .await
        .map_err(ConfigError::from)?
    }
    async fn import_config(&self, raw: String) -> Result<Protocol, ConfigError> {
        self.call("import_config", |client| async move {
            client
                .import_config(RemoteActor::deadline(CALL_DEADLINE), raw)
                .await
        })
        .await
        .map_err(ConfigError::from)?
    }

    async fn clear_configs(&self) -> Result<(), IntentError> {
        self.call("clear_configs", |client| async move {
            client
                .clear_configs(RemoteActor::deadline(CALL_DEADLINE))
                .await
        })
        .await
        .map_err(IntentError::from)?
    }

    async fn forget_preferred(&self) -> Result<(), IntentError> {
        self.call("forget_preferred", |client| async move {
            client
                .forget_preferred(RemoteActor::deadline(CALL_DEADLINE))
                .await
        })
        .await
        .map_err(IntentError::from)?
    }

    async fn await_quiescent(&self) {
        let _ = self
            .call("await_quiescent", |client| async move {
                client
                    .await_quiescent(RemoteActor::deadline(CYCLE_DEADLINE))
                    .await
            })
            .await;
    }

    async fn flush_configs(&self) {
        let _ = self
            .call("flush_configs", |client| async move {
                client
                    .flush_configs(RemoteActor::deadline(CALL_DEADLINE))
                    .await
            })
            .await;
    }

    /// Deliberately nothing, and it needs no method on the wire.
    ///
    /// Whoever watches the network is in the process that holds the actor — on Android the `:vpn`
    /// service, which registers the callback and reports through its own local handle. This side
    /// is the UI, which is frozen by the cached-app freezer at exactly the moments a link report
    /// would matter, so a watcher here would be the one that could not do the job. Sending its
    /// verdict across the socket would be one process telling another about a device they share.
    async fn report_link(&self, _link: Link) {}

    /// Nothing, for the same reason: only the process holding a `VpnService` instance can ask the
    /// system how it is running us, and that is the one the actor lives in.
    async fn report_vpn_mode(&self, _mode: SystemVpnMode) {}
}

/// The three log calls, which are about the process rather than about the tunnel.
///
/// Separate from [`TunnelControl`] because they answer a different question — "what is that
/// process writing to its log" — and because the capture session that needs them exists on
/// platforms where there is no second process at all.
#[async_trait::async_trait]
impl crate::logging::capture::LogRelay for RemoteActor {
    async fn foldfin_diagnostics(
        &self,
        mode: Option<crate::diagnostics::DiagnosticMode>,
        clear: bool,
    ) -> Result<crate::diagnostics::DiagnosticStatus, String> {
        self.check_reports().await?;
        self.call("foldfin_diagnostics", |client| async move {
            client
                .foldfin_diagnostics(Self::deadline(CALL_DEADLINE), mode, clear)
                .await
        })
        .await
        .map_err(|e| e.to_string())
    }
    async fn foldfin_report(&self, version: String) -> Result<Vec<u8>, String> {
        self.check_reports().await?;
        use base64::{Engine, engine::general_purpose::STANDARD};
        let encoded = self
            .call("foldfin_report", |client| async move {
                client
                    .foldfin_report(Self::deadline(CALL_DEADLINE), version)
                    .await
            })
            .await
            .map_err(|e| e.to_string())??;
        STANDARD
            .decode(encoded)
            .map_err(|_| "Invalid report from VPN service".into())
    }

    async fn set_log_config(&self, config: &crate::logging::LogConfig) {
        let config = config.clone();
        let _ = self
            .call("set_log_config", |client| async move {
                client
                    .set_log_config(RemoteActor::deadline(CALL_DEADLINE), config)
                    .await
            })
            .await;
    }

    async fn start_log_capture(&self, capture_id: &str) {
        let capture_id = capture_id.to_string();
        let _ = self
            .call("start_log_capture", |client| async move {
                client
                    .start_log_capture(RemoteActor::deadline(CALL_DEADLINE), capture_id)
                    .await
            })
            .await;
    }

    async fn stop_log_capture(&self) {
        let _ = self
            .call("stop_log_capture", |client| async move {
                client
                    .stop_log_capture(RemoteActor::deadline(CALL_DEADLINE))
                    .await
            })
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Error;
    use std::path::Path;

    fn failure_for(errno: i32) -> CallFailure {
        CallFailure::from_connect(
            Path::new("/run/floppa-vpn/vpn.sock"),
            Error::from_raw_os_error(errno),
        )
    }

    /// The distinction the type exists for: "you may not" is not "there is nothing there".
    #[test]
    fn a_refused_connect_is_not_permitted_and_everything_else_is_unreachable() {
        for errno in [libc::EACCES, libc::EPERM] {
            assert!(
                matches!(failure_for(errno), CallFailure::NotPermitted { .. }),
                "errno {errno}"
            );
        }
        for errno in [
            libc::ENOENT,
            libc::ECONNREFUSED,
            libc::ENOTDIR,
            libc::ETIMEDOUT,
        ] {
            assert!(
                matches!(failure_for(errno), CallFailure::Unreachable { .. }),
                "errno {errno}"
            );
        }
    }

    /// The existing kinds keep their meaning: only a refusal becomes the new one.
    #[test]
    fn each_failure_maps_to_its_own_kind_in_every_error_type() {
        let refused = failure_for(libc::EACCES);
        let missing = failure_for(libc::ENOENT);

        assert_eq!(
            SettingsFault::from(refused.clone()),
            SettingsFault::NotPermitted
        );
        assert_eq!(
            IntentError::from(refused.clone()),
            IntentError::NotPermitted
        );
        assert_eq!(ConfigError::from(refused), ConfigError::NotPermitted);

        assert_eq!(
            SettingsFault::from(missing.clone()),
            SettingsFault::Unavailable
        );
        assert_eq!(IntentError::from(missing.clone()), IntentError::ActorGone);
        assert_eq!(ConfigError::from(missing), ConfigError::ActorGone);
    }

    struct AlwaysRunning;

    #[async_trait::async_trait]
    impl TunnelProcess for AlwaysRunning {
        async fn ensure_running(&self) -> Result<(), String> {
            Ok(())
        }
    }

    fn remote_at(dir: &Path) -> Arc<RemoteActor> {
        let spawn: crate::actor::Spawn = Arc::new(|task| {
            tokio::spawn(task);
        });
        RemoteActor::new(dir, Arc::new(AlwaysRunning), &spawn)
    }

    /// End to end over a real socket: a socket this user may not open reaches every caller as
    /// `not_permitted`, and the mirror does not invent a state for it.
    #[tokio::test]
    async fn a_socket_this_user_may_not_open_reaches_callers_as_not_permitted() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            // Root is refused nothing, so there is nothing to observe.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SOCKET_NAME);
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        // As a `root:floppa 0660` socket looks to a session without the group.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();

        let remote = remote_at(dir.path());
        assert_eq!(
            remote.get_settings().await,
            Err(SettingsFault::NotPermitted)
        );
        assert_eq!(
            remote.set_intent(IntentRequest::Down).await,
            Err(IntentError::NotPermitted)
        );
        assert_eq!(
            remote.import_config("[Interface]\n".into()).await,
            Err(ConfigError::NotPermitted)
        );
        assert_eq!(
            remote.await_cycle(IntentEpoch(1)).await,
            Err(IntentError::NotPermitted)
        );
        assert!(
            remote
                .set_session(None)
                .await
                .is_err_and(|e| e.to_string().contains("may not use")),
            "the session error must say why"
        );
        // Unreachable is never rendered as anything but "nothing observed yet".
        assert_eq!(remote.snapshot().phase, TunnelState::initial().phase);
    }

    /// And with nothing there at all, the kinds every caller already handled are unchanged.
    #[tokio::test]
    async fn a_missing_socket_keeps_the_existing_kinds() {
        let dir = tempfile::tempdir().unwrap();
        let remote = remote_at(dir.path());
        assert_eq!(remote.get_settings().await, Err(SettingsFault::Unavailable));
        assert_eq!(
            remote.set_intent(IntentRequest::Down).await,
            Err(IntentError::ActorGone)
        );
        assert_eq!(
            remote.import_config("[Interface]\n".into()).await,
            Err(ConfigError::ActorGone)
        );
    }

    /// A socket file left behind by a process that is gone refuses connections: unreachable, not
    /// refused, whatever its permission bits say to a user who may open it.
    #[tokio::test]
    async fn a_stale_socket_is_unreachable_not_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SOCKET_NAME);
        drop(tokio::net::UnixListener::bind(&path).unwrap());
        assert!(path.exists());
        let remote = remote_at(dir.path());
        assert_eq!(remote.get_settings().await, Err(SettingsFault::Unavailable));
    }
}
