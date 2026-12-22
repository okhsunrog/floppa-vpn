//! The actor's boundary, served over a socket.
//!
//! This runs in the process that owns the actor — on Android that is `:vpn` — and answers whoever
//! holds the other end of [`TunnelControl`](crate::actor::handle::TunnelControl). Every method
//! is a straight delegation to the local handle: the decisions are the actor's, and this file only
//! carries them across a process boundary.
//!
//! It is `#[cfg(unix)]` rather than Android-only for two reasons. Its tests then run on the host,
//! against a real socket, which is where a change to this is actually watched. And splitting the
//! desktop app into a privileged helper and a UI later needs this exact machinery rather than a
//! second copy of it.

use super::rpc::{Published, STATE_HOLD, SessionError, VpnRpc};
pub use super::rpc_listener::RpcServerHandle;
use crate::actor::handle::{IntentRequest, TunnelHandle};
use crate::actor::types::{CycleOutcome, IntentAccepted, IntentEpoch, IntentError, TunnelState};
use crate::protocol::Protocol;
use crate::settings::{Settings, SettingsFault, SettingsState};
use crate::store::ConfigError;
use futures::StreamExt;
use std::sync::Arc;
use tarpc::context::Context;
use tarpc::server::Channel;
use tokio_util::codec::length_delimited::LengthDelimitedCodec;
use tracing::{debug, warn};

/// Somewhere to keep the credentials a client hands over, on that client's behalf.
///
/// A trait, and the payload opaque, for the reason [`VpnRpc::set_session`] gives: this crate must
/// not learn what a server session is. The process that *does* know supplies one of these, and a
/// process with nothing to keep — Android, where the two ends share a file — supplies none.
pub trait SessionSink: Send + Sync + 'static {
    /// Store `session`, or remove what is stored when it is `None`.
    fn store(&self, session: Option<String>) -> Result<(), String>;
}

#[derive(Clone)]
struct ActorServer {
    handle: TunnelHandle,
    /// `None` where sessions are not this process's to keep. Not a no-op: a caller that asked is
    /// told so, rather than being led to believe a credential was stored somewhere it was not.
    session: Option<Arc<dyn SessionSink>>,
    /// Identity of this run of the actor. Random per process: it is only ever compared for
    /// equality, and what it has to be is *different from the last run's*.
    boot: u64,
    /// What this build speaks. A field rather than the constant read inline, so a test can stand
    /// up a server that disagrees — which is the whole point of carrying it, and not something
    /// that can otherwise be arranged from inside one build.
    protocol: u32,
}

impl ActorServer {
    fn new(handle: TunnelHandle, session: Option<Arc<dyn SessionSink>>, protocol: u32) -> Self {
        // `RandomState` is seeded per process by the standard library: entropy with no dependency
        // and no syscall, and equality is all this value is ever used for.
        let boot = {
            use std::hash::{BuildHasher, Hasher};
            std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish()
        };
        Self {
            handle,
            session,
            boot,
            protocol,
        }
    }

    fn published(&self, state: TunnelState) -> Published {
        Published {
            boot: self.boot,
            state,
            protocol: self.protocol,
            foldfin_reports: true,
        }
    }
}

impl VpnRpc for ActorServer {
    async fn get_settings(self, _ctx: Context) -> Result<SettingsState, SettingsFault> {
        self.handle.get_settings().await
    }
    async fn update_settings(
        self,
        _ctx: Context,
        expected_revision: u32,
        settings: Settings,
    ) -> Result<SettingsState, SettingsFault> {
        self.handle
            .update_settings(expected_revision, settings)
            .await
    }

    async fn state_since(self, _ctx: Context, boot: u64, seq: u64) -> Published {
        let mut states = self.handle.states();
        // A caller from a previous run knows nothing about this one, whatever its seq says.
        if boot != self.boot {
            return self.published(states.borrow().clone());
        }
        // Anything already newer is answered on the spot: the client is behind, not waiting.
        if states.borrow().seq > seq {
            return self.published(states.borrow().clone());
        }
        // Otherwise hold the call open. The timeout is not a failure — it returns whatever is
        // current, the client asks again with the same `seq`, and an idle connection proves itself
        // alive every hold instead of sitting silent forever.
        let held = tokio::time::timeout(STATE_HOLD, async {
            while states.changed().await.is_ok() {
                if states.borrow().seq > seq {
                    return;
                }
            }
        })
        .await;
        if held.is_err() {
            debug!(
                seq,
                "nothing new within the hold; answering with the current state"
            );
        }
        let state = states.borrow().clone();
        self.published(state)
    }

    async fn set_intent(
        self,
        _ctx: Context,
        intent: IntentRequest,
    ) -> Result<IntentAccepted, IntentError> {
        self.handle.set_intent(intent).await
    }

    async fn await_cycle(
        self,
        _ctx: Context,
        epoch: IntentEpoch,
    ) -> Result<CycleOutcome, IntentError> {
        self.handle.await_cycle(epoch).await
    }

    async fn foldfin_token(self, _ctx: Context) -> Result<Option<String>, ConfigError> {
        self.handle.foldfin_token().await
    }
    async fn import_config(self, _ctx: Context, raw: String) -> Result<Protocol, ConfigError> {
        self.handle.import_config(raw).await
    }

    async fn clear_configs(self, _ctx: Context) -> Result<(), IntentError> {
        self.handle.clear_configs().await
    }

    async fn forget_preferred(self, _ctx: Context) -> Result<(), IntentError> {
        self.handle.forget_preferred().await
    }

    async fn await_quiescent(self, _ctx: Context) {
        self.handle.await_quiescent().await
    }

    async fn flush_configs(self, _ctx: Context) {
        self.handle.flush_configs().await
    }

    async fn set_log_config(self, _ctx: Context, config: crate::logging::LogConfig) {
        crate::logging::apply_log_config(&config);
    }

    async fn start_log_capture(self, _ctx: Context, capture_id: String) {
        let Some(log_dir) = crate::logging::get_log_dir() else {
            warn!("cannot start a log capture here: the log directory is not initialised");
            return;
        };
        if let Err(e) = crate::logging::start_file_capture(log_dir, "vpn", &capture_id) {
            warn!("failed to start the log capture: {e}");
        }
    }

    async fn stop_log_capture(self, _ctx: Context) {
        let _ = crate::logging::stop_file_capture();
    }

    async fn foldfin_diagnostics(
        self,
        _ctx: Context,
        mode: Option<crate::diagnostics::DiagnosticMode>,
        clear: bool,
    ) -> crate::diagnostics::DiagnosticStatus {
        crate::diagnostics::control(mode, clear)
    }
    async fn foldfin_report(self, _ctx: Context, app_version: String) -> Result<String, String> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        crate::diagnostics::export(app_version)
            .await
            .map(|data| STANDARD.encode(data))
    }

    async fn resume_on_boot(self, _ctx: Context) -> bool {
        self.handle
            .get_settings()
            .await
            .map(|state| state.document.settings.startup.connect_on_boot)
            .unwrap_or(false)
    }

    async fn set_resume_on_boot(self, _ctx: Context, enabled: bool) -> Result<(), SessionError> {
        let mut state = self
            .handle
            .get_settings()
            .await
            .map_err(|e| SessionError::Failed {
                detail: e.to_string(),
            })?;
        state.document.settings.startup.connect_on_boot = enabled;
        self.handle
            .update_settings(state.document.revision, state.document.settings)
            .await
            .map(|_| ())
            .map_err(|e| SessionError::Failed {
                detail: e.to_string(),
            })
    }

    async fn saved_intent(self, _ctx: Context) -> Option<crate::actor::handle::IntentRequest> {
        crate::autostart::last_intent()
    }

    async fn resume(self, _ctx: Context) -> Result<Option<IntentAccepted>, IntentError> {
        // Read here rather than remembered in this struct: it is written by whichever cycle last
        // connected, which may well be a cycle that happened after this server started.
        let Some(request) = crate::autostart::last_intent() else {
            debug!("asked to resume, and nothing has ever connected here");
            return Ok(None);
        };
        let private_routes = match request {
            crate::actor::handle::IntentRequest::Up { params, .. } => params.private_routes,
            crate::actor::handle::IntentRequest::Configured { private_routes } => private_routes,
            crate::actor::handle::IntentRequest::Down
            | crate::actor::handle::IntentRequest::Suspend
            | crate::actor::handle::IntentRequest::Temporary { .. } => return Ok(None),
        };
        self.handle
            .set_intent(crate::actor::handle::IntentRequest::Configured { private_routes })
            .await
            .map(Some)
    }

    async fn set_session(self, _ctx: Context, session: Option<String>) -> Result<(), SessionError> {
        let Some(sink) = self.session.as_ref() else {
            return Err(SessionError::NotKept);
        };
        // Whether it arrived or was taken away, and never what was in it: this is a bearer token.
        let what = if session.is_some() {
            "stored"
        } else {
            "cleared"
        };
        // On a blocking thread: the store writes a file and fsyncs it, and the reactor thread this
        // runs on is the one carrying every other client's calls.
        let result = tokio::task::spawn_blocking({
            let sink = sink.clone();
            move || sink.store(session)
        })
        .await
        .unwrap_or_else(|e| Err(format!("the store task did not finish: {e}")));

        match result {
            Ok(()) => {
                debug!("the server session was {what} on a client's behalf");
                Ok(())
            }
            Err(detail) => {
                warn!("a client's session could not be {what}: {detail}");
                Err(SessionError::Failed { detail })
            }
        }
    }
}

/// Serve the actor on a Unix socket until the returned handle is dropped or shut down.
///
/// One server per process, not one per tunnel: what is being served is the actor, which outlives
/// every individual tunnel and every client that connects to ask about one.
/// `session` is where a client's credentials are kept on its behalf, or `None` where that is not
/// this process's job — see [`SessionSink`].
pub fn serve(
    socket_path: &str,
    handle: TunnelHandle,
    session: Option<Arc<dyn SessionSink>>,
) -> Result<RpcServerHandle, String> {
    serve_at_protocol(socket_path, handle, session, super::rpc::PROTOCOL_VERSION)
}

/// [`serve`], answering as a build that speaks `protocol`.
///
/// Only a test has a reason to pass anything but [`PROTOCOL_VERSION`](super::rpc::PROTOCOL_VERSION):
/// what it exists to check is what a client does when the two disagree, and one build cannot
/// disagree with itself.
fn serve_at_protocol(
    socket_path: &str,
    handle: TunnelHandle,
    session: Option<Arc<dyn SessionSink>>,
    protocol: u32,
) -> Result<RpcServerHandle, String> {
    super::rpc_listener::listen(
        std::path::Path::new(socket_path),
        connection_handler(ActorServer::new(handle, session, protocol)),
    )
    .map_err(|e| format!("failed to bind the actor socket at {socket_path}: {e}"))
}

/// Serve the actor on a listener this process did not bind — systemd's, in the system service.
///
/// Infallible where [`serve`] is not: there is nothing left to fail at, the socket already exists
/// and is already listening.
#[cfg(target_os = "linux")]
pub fn serve_on_listener(
    listener: tokio::net::UnixListener,
    handle: TunnelHandle,
    session: Option<Arc<dyn SessionSink>>,
) -> RpcServerHandle {
    super::rpc_listener::serve_on(
        listener,
        connection_handler(ActorServer::new(
            handle,
            session,
            super::rpc::PROTOCOL_VERSION,
        )),
    )
}

/// One accepted connection, framed and handed to tarpc, ending when its generation does.
fn connection_handler(
    server: ActorServer,
) -> impl FnMut(tokio::net::UnixStream, tokio_util::sync::CancellationToken) + Send + 'static {
    move |stream, cancel| {
        debug!("a client connected to the actor");
        let framed = LengthDelimitedCodec::builder().new_framed(stream);
        let transport = tarpc::serde_transport::new(framed, tokio_serde::formats::Json::default());
        let channel = tarpc::server::BaseChannel::with_defaults(transport);
        let server = server.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = channel.execute(server.serve()).for_each(|resp| async {
                    tokio::spawn(resp);
                }) => debug!("a client disconnected from the actor"),
                _ = cancel.cancelled() => debug!("the server is shutting down; closing a connection"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actor::handle::TunnelControl;
    use crate::actor::types::{IntentView, Phase, TunnelParams};
    use crate::remote::{RemoteActor, TunnelProcess};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::watch;

    /// An actor that only records. What is under test is the boundary, not the decisions.
    struct FakeActor {
        state: watch::Receiver<TunnelState>,
        intents: std::sync::Mutex<Vec<IntentRequest>>,
    }

    #[async_trait::async_trait]
    impl crate::actor::handle::TunnelControl for FakeActor {
        async fn get_settings(&self) -> Result<SettingsState, SettingsFault> {
            Ok(SettingsState {
                document: crate::settings::SettingsDocument::defaults(),
                intent_revision: None,
            })
        }
        async fn update_settings(
            &self,
            _: u32,
            _: Settings,
        ) -> Result<SettingsState, SettingsFault> {
            Err(SettingsFault::Unavailable)
        }

        fn snapshot(&self) -> TunnelState {
            self.state.borrow().clone()
        }
        fn states(&self) -> watch::Receiver<TunnelState> {
            self.state.clone()
        }
        async fn set_intent(&self, intent: IntentRequest) -> Result<IntentAccepted, IntentError> {
            self.intents.lock().unwrap().push(intent);
            Ok(IntentAccepted {
                epoch: IntentEpoch(1),
            })
        }
        async fn await_cycle(&self, _: IntentEpoch) -> Result<CycleOutcome, IntentError> {
            Ok(CycleOutcome::Down)
        }
        async fn foldfin_token(&self) -> Result<Option<String>, ConfigError> {
            Ok(None)
        }
        async fn import_config(&self, raw: String) -> Result<Protocol, ConfigError> {
            if raw.is_empty() {
                Err(ConfigError::Empty)
            } else {
                Ok(Protocol::AmneziaWg)
            }
        }
        async fn clear_configs(&self) -> Result<(), IntentError> {
            Ok(())
        }
        async fn forget_preferred(&self) -> Result<(), IntentError> {
            Err(IntentError::ActorGone)
        }
        async fn await_quiescent(&self) {}
        async fn flush_configs(&self) {}
        async fn report_link(&self, _: crate::actor::types::Link) {}
        async fn report_vpn_mode(&self, _: crate::actor::types::SystemVpnMode) {}
    }

    /// A process that is always already there. Starting one is a platform's business, not this
    /// boundary's, and every platform that has one tests it on the platform.
    struct AlwaysRunning(AtomicUsize);

    #[async_trait::async_trait]
    impl TunnelProcess for AlwaysRunning {
        async fn ensure_running(&self) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    static DIAGNOSTIC_TEST: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    // Use the same pre-bound socket entry point as the Linux system service.
    // Each UI lives in a different process, so the test would fail if a client
    // accidentally read a local recorder on either side of the restart.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn system_service_records_while_both_ui_processes_are_gone() {
        let _lock = DIAGNOSTIC_TEST.lock().await;
        use crate::diagnostics::{self, DiagnosticMode};
        use crate::logging::capture::LogRelay;
        const CHILD: &str = "FLOPPA_TEST_DIAGNOSTIC_SOCKET_DIR";
        if let Some(folder) = std::env::var_os(CHILD) {
            let remote = RemoteActor::new(
                std::path::Path::new(&folder),
                Arc::new(AlwaysRunning(AtomicUsize::new(0))),
                &spawner(),
            );
            if std::env::var_os("FLOPPA_TEST_DIAGNOSTIC_EXPORT").is_none() {
                remote
                    .foldfin_diagnostics(Some(DiagnosticMode::Detailed), true)
                    .await
                    .unwrap();
            } else {
                let status = remote.foldfin_diagnostics(None, false).await.unwrap();
                assert_eq!(status.mode, DiagnosticMode::Detailed);
                let report = remote.foldfin_report("qa".into()).await.unwrap();
                let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(report.as_slice()));
                let mut events = String::new();
                for entry in tar.entries().unwrap() {
                    let mut e = entry.unwrap();
                    if e.path().unwrap().as_ref() == std::path::Path::new("events.jsonl") {
                        std::io::Read::read_to_string(&mut e, &mut events).unwrap();
                    }
                }
                assert!(events.contains("ui_absent"));
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let listener =
            tokio::net::UnixListener::bind(dir.path().join(crate::rpc::SOCKET_NAME)).unwrap();
        let (_tx, state) = watch::channel(TunnelState::initial());
        let actor = Arc::new(FakeActor {
            state,
            intents: Default::default(),
        });
        let server = serve_on_listener(listener, TunnelHandle::remote(actor), None);
        for export in [false, true] {
            let mut cmd = tokio::process::Command::new(std::env::current_exe().unwrap());
            cmd.arg("--exact")
                .arg("rpc_server::tests::system_service_records_while_both_ui_processes_are_gone")
                .env(CHILD, dir.path());
            if export {
                diagnostics::event("ui_absent", "ok", Duration::from_millis(250));
                cmd.env("FLOPPA_TEST_DIAGNOSTIC_EXPORT", "yes");
            }
            let result = cmd.kill_on_drop(true).output().await.unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "child result {result:?}"
            );
        }
        diagnostics::control(Some(DiagnosticMode::Normal), true);
        server.shutdown();
    }
    // Independent socket clients exercise the systemd and Android transport.
    #[tokio::test]
    async fn diagnostics_survive_detaching_the_ui_from_a_running_service() {
        let _lock = DIAGNOSTIC_TEST.lock().await;
        use crate::diagnostics::{self, DiagnosticMode};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::rpc::SOCKET_NAME);
        let (_tx, state) = watch::channel(TunnelState::initial());
        let actor = Arc::new(FakeActor {
            state,
            intents: Default::default(),
        });
        let server = serve(path.to_str().unwrap(), TunnelHandle::remote(actor), None).unwrap();
        let connect = || async {
            let stream = tokio::net::UnixStream::connect(&path).await.unwrap();
            let framed = LengthDelimitedCodec::builder().new_framed(stream);
            let transport =
                tarpc::serde_transport::new(framed, tokio_serde::formats::Json::default());
            crate::rpc::VpnRpcClient::new(tarpc::client::Config::default(), transport).spawn()
        };
        let ui = connect().await;
        let state = ui
            .foldfin_diagnostics(
                tarpc::context::current(),
                Some(DiagnosticMode::Research),
                true,
            )
            .await
            .unwrap();
        assert_eq!(state.mode, DiagnosticMode::Research);
        drop(ui);
        diagnostics::event("recovery", "ok", Duration::from_secs(7));
        let ui = connect().await;
        let state = ui
            .foldfin_diagnostics(tarpc::context::current(), None, false)
            .await
            .unwrap();
        assert_eq!(state.mode, DiagnosticMode::Research);
        assert!(state.events >= 1);
        let archive = ui
            .foldfin_report(tarpc::context::current(), "test".into())
            .await
            .unwrap()
            .unwrap();
        use base64::{Engine, engine::general_purpose::STANDARD};
        let archive = STANDARD.decode(archive).unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive.as_slice()));
        let mut events = String::new();
        for entry in tar.entries().unwrap() {
            let mut entry = entry.unwrap();
            if entry.path().unwrap().to_string_lossy() == "events.jsonl" {
                std::io::Read::read_to_string(&mut entry, &mut events).unwrap();
            }
        }
        assert!(events.contains("recovery"));
        ui.foldfin_diagnostics(
            tarpc::context::current(),
            Some(DiagnosticMode::Normal),
            true,
        )
        .await
        .unwrap();
        server.shutdown_and_unlink();
    }
    fn spawner() -> crate::actor::Spawn {
        Arc::new(|task| {
            tokio::spawn(task);
        })
    }

    fn connected(seq: u64) -> TunnelState {
        let mut state = TunnelState::initial();
        state.seq = seq;
        state.phase = Phase::Connected;
        state.intent = IntentView::Up;
        state.protocol = Some(Protocol::AmneziaWg);
        state
    }

    /// Wait for the mirror to satisfy a predicate, or say what it was stuck at.
    async fn wait_for(
        remote: &RemoteActor,
        what: &str,
        pred: impl Fn(&TunnelState) -> bool,
    ) -> TunnelState {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let state = remote.snapshot();
            if pred(&state) {
                return state;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; mirror holds {:?}",
                remote.snapshot()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn the_mirror_follows_the_actor_across_a_restart_of_the_process_holding_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::rpc::SOCKET_NAME);
        let socket = path.to_string_lossy().to_string();

        let (state_tx, state_rx) = watch::channel(TunnelState::initial());
        let actor = Arc::new(FakeActor {
            state: state_rx,
            intents: std::sync::Mutex::new(Vec::new()),
        });
        let server = serve(&socket, TunnelHandle::remote(actor.clone()), None).expect("bind");

        let process = Arc::new(AlwaysRunning(AtomicUsize::new(0)));
        let remote = RemoteActor::new(dir.path(), process.clone(), &spawner());

        // Nothing has been heard yet, and the mirror says exactly that rather than claiming there
        // is no tunnel.
        assert_eq!(remote.snapshot().phase, Phase::Unknown);

        state_tx.send(connected(1)).expect("publish");
        let seen = wait_for(&remote, "the first state", |s| s.seq == 1).await;
        assert_eq!(seen.phase, Phase::Connected);
        assert_eq!(seen.protocol, Some(Protocol::AmneziaWg));

        // A second publish arrives on the same connection.
        state_tx.send(connected(2)).expect("publish");
        wait_for(&remote, "the next state", |s| s.seq == 2).await;

        // The process holding the actor goes away. The mirror must *keep what it last knew*: a
        // socket that is not there is not evidence that a tunnel stopped.
        server.shutdown_and_unlink();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            remote.snapshot().phase,
            Phase::Connected,
            "an unreachable process must never read as a tunnel that went down"
        );

        // It comes back as a *restarted process*: a new actor, whose sequence starts again from
        // the beginning. This is the case sequence numbers alone cannot survive — the mirror holds
        // seq 2 and everything the new run publishes is seq 1 — and it is the ordinary path after
        // Android restarts the service, not an exotic one. What makes it work is that the run has
        // an identity of its own, so a mismatch is adopted instead of compared.
        let (fresh_tx, fresh_rx) = watch::channel(TunnelState::initial());
        let mut restarted = TunnelState::initial();
        restarted.seq = 1;
        restarted.phase = Phase::Disconnected;
        fresh_tx.send(restarted).expect("publish");
        let fresh_actor = Arc::new(FakeActor {
            state: fresh_rx,
            intents: std::sync::Mutex::new(Vec::new()),
        });
        let _server = serve(&socket, TunnelHandle::remote(fresh_actor), None).expect("rebind");

        wait_for(&remote, "the state of the restarted process", |s| {
            s.phase == Phase::Disconnected
        })
        .await;
        assert_eq!(
            remote.snapshot().seq,
            1,
            "the new run's numbering is adopted, not filtered against the old one's"
        );

        // And it keeps following that run from there.
        let mut later = connected(2);
        later.assigned_ip = Some("10.0.0.9/32".into());
        fresh_tx.send(later).expect("publish");
        wait_for(&remote, "the next state of the new run", |s| {
            s.assigned_ip.as_deref() == Some("10.0.0.9/32")
        })
        .await;
    }

    #[tokio::test]
    async fn every_operation_crosses_and_comes_back_typed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::rpc::SOCKET_NAME);
        let (_state_tx, state_rx) = watch::channel(TunnelState::initial());
        let actor = Arc::new(FakeActor {
            state: state_rx,
            intents: std::sync::Mutex::new(Vec::new()),
        });
        let _server = serve(
            &path.to_string_lossy(),
            TunnelHandle::remote(actor.clone()),
            None,
        )
        .expect("bind");

        let process = Arc::new(AlwaysRunning(AtomicUsize::new(0)));
        let remote = RemoteActor::new(dir.path(), process.clone(), &spawner());
        use crate::actor::handle::TunnelControl as _;

        let up = IntentRequest::Up {
            order: vec![Protocol::AmneziaWg, Protocol::WireGuard],
            params: TunnelParams::default(),
        };
        assert_eq!(
            remote.set_intent(up.clone()).await,
            Ok(IntentAccepted {
                epoch: IntentEpoch(1)
            })
        );
        assert_eq!(
            actor.intents.lock().unwrap().as_slice(),
            &[up],
            "the intent arrived as it was sent"
        );
        assert_eq!(
            process.0.load(Ordering::SeqCst),
            1,
            "an Up makes sure the process exists first"
        );

        assert_eq!(remote.foldfin_token().await, Ok(None));

        // A Down does not: there is nothing to start a service for.
        assert!(remote.set_intent(IntentRequest::Down).await.is_ok());
        assert_eq!(process.0.load(Ordering::SeqCst), 1);

        assert_eq!(
            remote.await_cycle(IntentEpoch(1)).await,
            Ok(CycleOutcome::Down)
        );
        assert_eq!(
            remote.import_config("[Interface]".into()).await,
            Ok(Protocol::AmneziaWg)
        );
        // Errors cross as errors, not as "the call failed".
        assert_eq!(
            remote.import_config(String::new()).await,
            Err(ConfigError::Empty)
        );
        assert_eq!(remote.clear_configs().await, Ok(()));
        assert_eq!(
            remote.forget_preferred().await,
            Err(IntentError::ActorGone),
            "a refusal from the actor is not the same as being unable to ask"
        );
        remote.await_quiescent().await;
        remote.flush_configs().await;
    }

    #[tokio::test]
    async fn a_process_that_is_not_there_refuses_rather_than_inventing_an_answer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let process = Arc::new(AlwaysRunning(AtomicUsize::new(0)));
        // Nothing is serving: no socket file at all.
        let remote = RemoteActor::new(dir.path(), process, &spawner());
        use crate::actor::handle::TunnelControl as _;

        assert_eq!(
            remote.set_intent(IntentRequest::Down).await,
            Err(IntentError::ActorGone)
        );
        assert_eq!(
            remote.import_config("x".into()).await,
            Err(ConfigError::ActorGone)
        );
        assert_eq!(
            remote.snapshot().phase,
            Phase::Unknown,
            "and it still does not claim to know that there is no tunnel"
        );
    }

    /// Records what it was asked to keep, so a test can tell "stored" from "cleared" from
    /// "never asked".
    #[derive(Default)]
    struct RecordingSink(std::sync::Mutex<Vec<Option<String>>>);

    impl SessionSink for RecordingSink {
        fn store(&self, session: Option<String>) -> Result<(), String> {
            self.0.lock().unwrap().push(session);
            Ok(())
        }
    }

    struct RefusingSink;

    impl SessionSink for RefusingSink {
        fn store(&self, _session: Option<String>) -> Result<(), String> {
            Err("the disk is full".into())
        }
    }

    async fn client_for(socket: &str) -> crate::rpc::VpnRpcClient {
        let stream = tokio::net::UnixStream::connect(socket)
            .await
            .expect("connect");
        let framed = LengthDelimitedCodec::builder().new_framed(stream);
        let transport = tarpc::serde_transport::new(framed, tokio_serde::formats::Json::default());
        crate::rpc::VpnRpcClient::new(tarpc::client::Config::default(), transport).spawn()
    }

    fn idle_actor() -> Arc<FakeActor> {
        let (_tx, rx) = watch::channel(TunnelState::initial());
        // The sender is dropped: nothing under test here ever publishes.
        Arc::new(FakeActor {
            state: rx,
            intents: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// The call a client makes so the service can talk to the server without it: the payload is
    /// opaque to everything it passes through, and `None` is a sign-out.
    #[tokio::test]
    async fn a_session_is_handed_over_and_taken_away_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir
            .path()
            .join(crate::rpc::SOCKET_NAME)
            .to_string_lossy()
            .to_string();
        let sink = Arc::new(RecordingSink::default());
        let _server = serve(
            &socket,
            TunnelHandle::remote(idle_actor()),
            Some(sink.clone()),
        )
        .expect("bind");

        let client = client_for(&socket).await;
        let ctx = || tarpc::context::current();

        assert_eq!(
            client
                .set_session(ctx(), Some("{\"token\":\"t\"}".into()))
                .await
                .expect("call"),
            Ok(())
        );
        assert_eq!(client.set_session(ctx(), None).await.expect("call"), Ok(()));

        let seen = sink.0.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![Some("{\"token\":\"t\"}".to_string()), None],
            "the payload crosses unchanged, and a sign-out arrives as one"
        );
    }

    /// Android: the two ends are one uid and share the file, so there is nothing for this to do.
    /// Said, rather than quietly succeeded — a caller that believed a credential had been stored
    /// somewhere would go on to rely on it.
    #[tokio::test]
    async fn a_peer_that_keeps_no_sessions_says_so_rather_than_pretending() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir
            .path()
            .join(crate::rpc::SOCKET_NAME)
            .to_string_lossy()
            .to_string();
        let _server = serve(&socket, TunnelHandle::remote(idle_actor()), None).expect("bind");

        let client = client_for(&socket).await;
        assert_eq!(
            client
                .set_session(tarpc::context::current(), Some("x".into()))
                .await
                .expect("call"),
            Err(crate::rpc::SessionError::NotKept)
        );
    }

    #[tokio::test]
    async fn a_store_that_failed_is_reported_as_a_failure_not_as_a_refusal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir
            .path()
            .join(crate::rpc::SOCKET_NAME)
            .to_string_lossy()
            .to_string();
        let _server = serve(
            &socket,
            TunnelHandle::remote(idle_actor()),
            Some(Arc::new(RefusingSink)),
        )
        .expect("bind");

        let client = client_for(&socket).await;
        let answer = client
            .set_session(tarpc::context::current(), Some("x".into()))
            .await
            .expect("call");
        assert_eq!(
            answer,
            Err(crate::rpc::SessionError::Failed {
                detail: "the disk is full".into()
            })
        );
    }

    /// What an update that replaced the binaries without restarting the service looks like from
    /// the client: a socket that answers, in a language this build does not speak.
    ///
    /// The mirror must not take the state. Two builds can disagree about what a field *means*,
    /// so a state read through the wrong version is not a worse state, it is not a state at all —
    /// and `Unknown`, which the whole design already uses for "nothing has been heard", is the
    /// honest thing to keep saying.
    #[tokio::test]
    async fn a_service_speaking_another_protocol_version_is_not_mirrored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(crate::rpc::SOCKET_NAME);
        let socket = path.to_string_lossy().to_string();

        let (state_tx, state_rx) = watch::channel(connected(1));
        let actor = Arc::new(FakeActor {
            state: state_rx,
            intents: std::sync::Mutex::new(Vec::new()),
        });
        let stale = serve_at_protocol(
            &socket,
            TunnelHandle::remote(actor.clone()),
            None,
            crate::rpc::PROTOCOL_VERSION + 1,
        )
        .expect("bind");

        let process = Arc::new(AlwaysRunning(AtomicUsize::new(0)));
        let remote = RemoteActor::new(dir.path(), process.clone(), &spawner());

        // Long enough for several polls to have been answered and refused.
        assert!(remote.set_intent(IntentRequest::Down).await.is_err());
        assert!(
            actor.intents.lock().unwrap().is_empty(),
            "an incompatible service must not receive a command before the mirror notices"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            remote.snapshot().phase,
            Phase::Unknown,
            "a state from a build speaking another version must not be adopted"
        );

        // And it recovers by itself once the service is restarted into the installed build, which
        // is the only thing the user can do about it.
        stale.shutdown_and_unlink();
        let current = serve(&socket, TunnelHandle::remote(actor), None).expect("rebind");
        state_tx.send(connected(2)).expect("publish");
        let seen = wait_for(&remote, "the state after a restart", |s| {
            s.phase == Phase::Connected
        })
        .await;
        assert_eq!(seen.seq, 2);
        drop(current);
    }
}
