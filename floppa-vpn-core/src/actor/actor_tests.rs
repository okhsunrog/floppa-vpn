//! The actor loop itself, driven end to end against a fake backend and a fake platform.
//!
//! The decision tables are covered row by row in `reconcile_tests.rs`; what those cannot see is
//! the routing *around* the tables — which report goes to which table while unwinding, when the
//! attempt handle is registered and forgotten, which epoch a waiter is released for, what happens
//! to a stale observation. Every test here runs the real loop with the clock paused, so a
//! deadline or a backoff elapses the instant nothing else can run.

use super::deployment::Deployment;
use super::handle::{AttemptReport, Command, IntentRequest, TunnelHandle};
use super::types::*;
use super::{TunnelActor, observer};
use crate::backend::{BackendError, VpnBackend};
use crate::platform::{DnsSnapshot, Gateway, IpFamily, Platform, PlatformError, TunParams};
use crate::protocol::{InterfaceName, Protocol};
use crate::rollback::{Applied, Evidence, Journal, RollbackStack, StackId, Step};
use crate::state::{ProtocolConfig, SavedVpnConfigs, WgConfig};
use crate::store::ConfigStore;
use async_trait::async_trait;
use ipnetwork::IpNetwork;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc, watch};

/// Literal endpoint so the ladder's `lookup_host` never touches DNS.
const WG_CONFIG: &str = "\
[Interface]
PrivateKey = aGVsbG93b3JsZGhlbGxvd29ybGRoZWxsb3dvcmxkMTI=
Address = 10.0.0.2/32
DNS = 1.1.1.1

[Peer]
PublicKey = aGVsbG93b3JsZGhlbGxvd29ybGRoZWxsb3dvcmxkMTI=
Endpoint = 127.0.0.1:51820
AllowedIPs = 0.0.0.0/0
";

// -------------------------------------------------------------------------------------- fakes

/// A backend whose tunnel is a flag: `start` raises it, `stop` lowers it, `observe` reports it.
/// Reachable by construction, like the in-process backend it stands in for.
#[derive(Default)]
struct FakeBackend {
    running: std::sync::Mutex<Option<RunningTunnel>>,
    starts: AtomicUsize,
    stops: AtomicUsize,
    /// Refuse every start, as a peer that was deleted server-side would look from here.
    refuse_starts: AtomicBool,
    first_address_silent: AtomicBool,
    recoveries: AtomicUsize,
    recovery_active: AtomicBool,
    recovery_blocked: AtomicBool,
    recovery_release: Notify,
    recovery_failures: AtomicUsize,
    recovery_rejected: AtomicBool,
    first_start_error: std::sync::Mutex<Option<BackendError>>,
    /// What the owner would say about how long the far side has been quiet. `None` until a test
    /// makes the tunnel go silent, which reads as "nothing to report" rather than "silent".
    silent_secs: std::sync::Mutex<Option<i64>>,
    probes: AtomicUsize,
    /// Whether a probe finds the far side there. A probe that succeeds also ends the silence, the
    /// way a real rehandshake does.
    probe_answers: AtomicBool,
}

impl FakeBackend {
    /// What an observation would report: the tunnel as started, carrying however long the far
    /// side has been quiet at this instant.
    fn running(&self) -> Option<RunningTunnel> {
        let silent_secs = *self.silent_secs.lock().unwrap();
        self.running
            .lock()
            .unwrap()
            .clone()
            .map(|rt| RunningTunnel { silent_secs, ..rt })
    }

    fn stops(&self) -> usize {
        self.stops.load(Ordering::SeqCst)
    }

    fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }

    /// The far side stops answering: what a peer deleted on the server looks like from inside the
    /// process that owns the tunnel.
    fn goes_silent(&self, secs: i64) {
        *self.silent_secs.lock().unwrap() = Some(secs);
    }

    /// Whether a probe finds anyone there. A probe that is answered also ends the silence, the way
    /// a real rehandshake does.
    fn answers_probes(&self, answers: bool) {
        self.probe_answers.store(answers, Ordering::SeqCst);
    }
}

#[async_trait]
impl VpnBackend for FakeBackend {
    async fn start(
        &self,
        config: &ProtocolConfig,
        _: &str,
        _: &TunParams,
        endpoint: SocketAddr,
    ) -> Result<(), BackendError> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.first_start_error.lock().unwrap().take() {
            return Err(error);
        }
        if self.refuse_starts.load(Ordering::SeqCst) {
            return Err(BackendError::Engine {
                detail: "start refused".into(),
            });
        }
        *self.running.lock().unwrap() = Some(RunningTunnel {
            carrier: (config.protocol() == Protocol::Foldfin).then_some(CarrierHealth::Ready),
            protocol: config.protocol(),
            generation: None,
            endpoint: endpoint.to_string(),
            address: config.address(),
            connected_secs: Some(0),
            params: None,
            silent_secs: Some(0),
        });
        Ok(())
    }

    async fn stop(&self) -> Result<(), BackendError> {
        assert!(
            !self.recovery_active.load(Ordering::SeqCst),
            "stop raced recovery"
        );
        self.stops.fetch_add(1, Ordering::SeqCst);
        *self.running.lock().unwrap() = None;
        Ok(())
    }

    async fn observe(&self) -> Observation {
        Observation {
            observed_at: Instant::now(),
            view: WorldView::Reachable(TunnelObservation {
                generation: 0,
                running: self.running(),
                starting: false,
                tun_ready: true,
                start_error: None,
                raw_stats: Some(RawStats::default()),
                // A handshake straight away, so verification passes without waiting.
                last_packet_secs: if self.first_address_silent.load(Ordering::SeqCst)
                    && self.starts.load(Ordering::SeqCst) == 1
                {
                    None
                } else {
                    Some(0)
                },
            }),
        }
    }

    async fn recover_carrier(&self) -> Result<(), BackendError> {
        struct Active<'a>(&'a AtomicBool);
        impl Drop for Active<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        assert!(!self.recovery_active.swap(true, Ordering::SeqCst));
        let _active = Active(&self.recovery_active);
        self.recoveries.fetch_add(1, Ordering::SeqCst);
        if self.recovery_blocked.load(Ordering::SeqCst) {
            self.recovery_release.notified().await;
        }
        if self.recovery_rejected.load(Ordering::SeqCst) {
            return Err(BackendError::ConnectionRejected {
                detail: "HTTP 403".into(),
            });
        }
        if self
            .recovery_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(BackendError::EndpointUnavailable {
                detail: "network unavailable".into(),
            });
        }
        self.running.lock().unwrap().as_mut().unwrap().carrier = Some(CarrierHealth::Ready);
        Ok(())
    }

    async fn ping(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn probe(&self) -> Result<(), BackendError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        if self.probe_answers.load(Ordering::SeqCst) {
            *self.silent_secs.lock().unwrap() = Some(0);
            Ok(())
        } else {
            Err(BackendError::Engine {
                detail: "no answer".into(),
            })
        }
    }
}

/// A platform on which every step succeeds. While attempts are parked, `preflight` waits at the
/// ladder's very first step so a test can act while an attempt is provably in flight; each
/// `release` lets exactly one parked attempt continue.
struct FakePlatform {
    shared_recovery: AtomicBool,
    shared_recoveries: AtomicUsize,
    park_attempts: AtomicBool,
    released: Notify,
    /// Panic inside the ladder's link step, as a bug in a real platform would.
    crash_attempts: AtomicBool,
    /// How many times DNS has been put back, so a recovery from the journal is observable.
    dns_restores: AtomicUsize,
    fail_dns_capture: AtomicBool,
    fail_dns_apply: AtomicBool,
}

impl FakePlatform {
    fn new() -> Self {
        Self {
            shared_recovery: AtomicBool::new(false),
            shared_recoveries: AtomicUsize::new(0),
            park_attempts: AtomicBool::new(false),
            released: Notify::new(),
            crash_attempts: AtomicBool::new(false),
            dns_restores: AtomicUsize::new(0),
            fail_dns_capture: AtomicBool::new(false),
            fail_dns_apply: AtomicBool::new(false),
        }
    }

    fn crash_attempts(&self) {
        self.crash_attempts.store(true, Ordering::SeqCst);
    }

    fn park_attempts(&self) {
        self.park_attempts.store(true, Ordering::SeqCst);
    }

    /// Release one parked attempt. A permit is stored if none is parked yet.
    fn release(&self) {
        self.released.notify_one();
    }
}

#[async_trait]
impl Platform for FakePlatform {
    async fn configure_mtu(&self, _: &InterfaceName, _: u16) -> Result<(), PlatformError> {
        Ok(())
    }
    fn has_shared_recovery(&self) -> bool {
        self.shared_recovery.load(Ordering::SeqCst)
    }
    async fn recover_network(&self) -> Result<(), PlatformError> {
        self.shared_recoveries.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn tun_params(&self) -> TunParams {
        TunParams::default()
    }
    async fn preflight(&self) -> Result<(), PlatformError> {
        if self.park_attempts.load(Ordering::SeqCst) {
            self.released.notified().await;
        }
        Ok(())
    }
    async fn prepare_link(&self, _: &InterfaceName) -> Result<(), PlatformError> {
        assert!(
            !self.crash_attempts.load(Ordering::SeqCst),
            "the fake platform was told to crash the attempt"
        );
        Ok(())
    }
    async fn release_link(&self, _: &InterfaceName) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn configure_address(
        &self,
        _: &InterfaceName,
        _: IpNetwork,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn deconfigure_address(
        &self,
        _: &InterfaceName,
        _: IpNetwork,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn default_gateway(&self, _: IpFamily) -> Result<Option<Gateway>, PlatformError> {
        Ok(None)
    }
    async fn interface_index(&self, _: &InterfaceName) -> Option<u32> {
        None
    }
    async fn add_endpoint_route(
        &self,
        _: IpAddr,
        _: Option<&Gateway>,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn remove_endpoint_route(
        &self,
        _: IpAddr,
        _: Option<&Gateway>,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn add_routes(
        &self,
        _: &InterfaceName,
        _: &[IpNetwork],
        _: Option<u32>,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn remove_routes(
        &self,
        _: &InterfaceName,
        _: &[IpNetwork],
        _: Option<u32>,
    ) -> Result<(), PlatformError> {
        Ok(())
    }
    async fn capture_dns(
        &self,
        _: &InterfaceName,
        _: Option<u32>,
    ) -> Result<DnsSnapshot, PlatformError> {
        if self.fail_dns_capture.load(Ordering::SeqCst) {
            return Err(PlatformError::Failed("DNS capture failed".into()));
        }
        Ok(DnsSnapshot::Resolvectl)
    }
    async fn configure_dns(
        &self,
        _: &InterfaceName,
        _: &[IpAddr],
        _: Option<u32>,
    ) -> Result<(), PlatformError> {
        if self.fail_dns_apply.load(Ordering::SeqCst) {
            return Err(PlatformError::Failed("DNS apply failed".into()));
        }
        Ok(())
    }
    async fn restore_dns(
        &self,
        _: &InterfaceName,
        _: &DnsSnapshot,
        _: Option<u32>,
    ) -> Result<(), PlatformError> {
        self.dns_restores.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn ipv6_enabled(&self) -> bool {
        false
    }
}

// ------------------------------------------------------------------------------------ harness

fn policy() -> Policy {
    Policy {
        // Generous, so no test trips over the attempt budget by accident. The budget itself is
        // exercised with `short_budget()` below.
        attempt_budget: Duration::from_secs(3600),
        reconnect_passes: Some(1),
        ..Policy::default()
    }
}

/// A budget an attempt can actually exceed, and room for a second pass to follow.
fn short_budget() -> Policy {
    Policy {
        attempt_budget: Duration::from_secs(2),
        reconnect_passes: Some(2),
        ..policy()
    }
}

fn configs() -> SavedVpnConfigs {
    SavedVpnConfigs {
        wireguard: Some(WgConfig::from_config_str(WG_CONFIG).expect("fixture must parse")),
        ..Default::default()
    }
}

fn up() -> IntentRequest {
    IntentRequest::Up {
        order: vec![Protocol::WireGuard],
        params: TunnelParams::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn dns_capture_and_apply_failures_abort_and_unwind_by_default() {
    for capture in [true, false] {
        let h = Harness::spawn(policy());
        h.platform.fail_dns_capture.store(capture, Ordering::SeqCst);
        h.platform.fail_dns_apply.store(!capture, Ordering::SeqCst);
        let epoch = h.set(up()).await;
        let CycleOutcome::Exhausted { failures } = h.outcome(epoch).await else {
            panic!("a DNS failure must not establish the tunnel");
        };
        assert!(matches!(
            failures[0].error,
            AttemptError::Platform {
                step: crate::rollback::StepKind::Dns,
                ..
            }
        ));
        assert!(h.backend.running().is_none());
        assert_eq!(h.backend.stops(), 1);
        // Apply can fail after a partial mutation and still needs undo. Capture has
        // not touched DNS, so only the preceding network steps need undo.
        assert_eq!(
            h.platform.dns_restores.load(Ordering::SeqCst),
            usize::from(!capture)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn dns_failure_tolerance_requires_an_explicit_policy() {
    for capture in [true, false] {
        let mut h = Harness::spawn(Policy {
            dns_failure: DnsFailurePolicy::Tolerate,
            ..policy()
        });
        h.platform.fail_dns_capture.store(capture, Ordering::SeqCst);
        h.platform.fail_dns_apply.store(!capture, Ordering::SeqCst);
        h.connect().await;
        let epoch = h.set(IntentRequest::Down).await;
        assert_eq!(h.outcome(epoch).await, CycleOutcome::Down);
        assert_eq!(
            h.platform.dns_restores.load(Ordering::SeqCst),
            usize::from(!capture)
        );
    }
}

struct Harness {
    handle: TunnelHandle,
    cmd_tx: mpsc::Sender<Command>,
    states: watch::Receiver<TunnelState>,
    backend: Arc<FakeBackend>,
    platform: Arc<FakePlatform>,
}

impl Harness {
    fn spawn(policy: Policy) -> Self {
        Self::spawn_with(policy, ConfigStore::in_memory(configs()), None)
    }

    fn spawn_with_store(policy: Policy, store: ConfigStore) -> Self {
        Self::spawn_with(policy, store, None)
    }

    /// A world where a tunnel is already running before the actor exists — Android after the UI
    /// process was swiped away, or an always-on start. The only way to reach adoption through the
    /// real loop.
    fn spawn_adopting(policy: Policy, running: RunningTunnel) -> Self {
        Self::spawn_with(policy, ConfigStore::in_memory(configs()), Some(running))
    }

    /// A process that died with network changes still applied, as the journal on disk records
    /// them. The only way to reach bootstrap's crash-recovery path through the real loop.
    fn spawn_recovering(policy: Policy, journal: Journal) -> Self {
        Self::spawn_inner(
            policy,
            ConfigStore::in_memory(configs()),
            None,
            Some(journal),
        )
    }

    fn spawn_with(policy: Policy, store: ConfigStore, running: Option<RunningTunnel>) -> Self {
        Self::spawn_inner(policy, store, running, None)
    }

    fn spawn_inner(
        policy: Policy,
        store: ConfigStore,
        running: Option<RunningTunnel>,
        journal: Option<Journal>,
    ) -> Self {
        Self::spawn_custom(policy, store, running, journal, |_| {})
    }

    fn spawn_custom(
        policy: Policy,
        store: ConfigStore,
        running: Option<RunningTunnel>,
        journal: Option<Journal>,
        configure: impl FnOnce(&mut TunnelActor),
    ) -> Self {
        let backend = Arc::new(FakeBackend::default());
        *backend.running.lock().unwrap() = running;
        let platform = Arc::new(FakePlatform::new());
        let (cmd_tx, cmd_rx) = mpsc::channel(super::CHANNEL_DEPTH);
        let (state_tx, state_rx) = watch::channel(TunnelState::initial());
        let mut actor = TunnelActor::new(
            backend.clone(),
            platform.clone(),
            journal,
            policy.clone(),
            store,
            Deployment::default(),
            cmd_tx.clone(),
            state_tx,
        );
        configure(&mut actor);
        tokio::spawn(observer(backend.clone(), cmd_tx.clone(), policy));
        tokio::spawn(actor.run(cmd_rx));
        Self {
            handle: TunnelHandle::new(cmd_tx.clone(), state_rx.clone()),
            cmd_tx,
            states: state_rx,
            backend,
            platform,
        }
    }

    /// Wait until the published state satisfies `pred`, or fail loudly.
    async fn wait_for(&mut self, what: &str, pred: impl Fn(&TunnelState) -> bool) -> TunnelState {
        let waited = tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if pred(&self.states.borrow()) {
                    return self.states.borrow().clone();
                }
                self.states.changed().await.expect("actor gone");
            }
        })
        .await;
        match waited {
            Ok(state) => state,
            Err(_) => panic!(
                "timed out waiting for {what}; last state: {:?}",
                self.states.borrow()
            ),
        }
    }

    async fn wait_for_phase(&mut self, phase: Phase) -> TunnelState {
        self.wait_for(&format!("phase {phase:?}"), |s| s.phase == phase)
            .await
    }

    async fn set(&self, intent: IntentRequest) -> IntentEpoch {
        self.handle
            .set_intent(intent)
            .await
            .expect("intent accepted")
            .epoch
    }

    async fn outcome(&self, epoch: IntentEpoch) -> CycleOutcome {
        tokio::time::timeout(Duration::from_secs(120), self.handle.await_cycle(epoch))
            .await
            .unwrap_or_else(|_| panic!("epoch {epoch} never resolved"))
            .expect("actor gone")
    }

    /// Bring a tunnel up through the real ladder.
    async fn connect(&mut self) -> IntentEpoch {
        let epoch = self.set(up()).await;
        assert!(matches!(
            self.outcome(epoch).await,
            CycleOutcome::Connected { .. }
        ));
        self.wait_for_phase(Phase::Connected).await;
        epoch
    }

    /// A report as the attempt task would send it, for the paths a cooperative ladder cannot be
    /// made to take on demand.
    async fn report(&self, epoch: IntentEpoch, result: AttemptResult) {
        self.cmd_tx
            .send(Command::AttemptDone(Box::new(AttemptReport {
                epoch,
                index: 0,
                result,
            })))
            .await
            .expect("actor gone");
    }
}

fn established(epoch: IntentEpoch) -> AttemptResult {
    AttemptResult::Established {
        view: UpStatus {
            epoch,
            protocol: Protocol::WireGuard,
            params: Some(TunnelParams::default()),
            adopted: false,
            server_endpoint: "127.0.0.1:51820".into(),
            assigned_ip: "10.0.0.2/32".into(),
            connected_at: 0,
            dark_since: None,
            probing_since: None,
            resolved: false,
        },
        stack: RollbackStack::default(),
    }
}

// -------------------------------------------------------------------------------------- tests

#[tokio::test(start_paused = true)]
async fn a_connect_goes_up_through_the_ladder_and_a_down_tears_it_down() {
    let mut h = Harness::spawn(policy());

    let up_epoch = h.connect().await;
    let state = h.states.borrow().clone();
    assert_eq!(state.protocol, Some(Protocol::WireGuard));
    assert_eq!(state.epoch, up_epoch);
    assert!(h.backend.running().is_some(), "the fake tunnel is running");

    let down_epoch = h.set(IntentRequest::Down).await;
    assert_eq!(h.outcome(down_epoch).await, CycleOutcome::Down);
    h.wait_for_phase(Phase::Disconnected).await;
    assert!(
        h.backend.running().is_none(),
        "the teardown stopped the tunnel"
    );
    assert_eq!(h.backend.stops(), 1, "one teardown, one stop");
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_goes_quiet_is_probed_and_kept_when_it_answers() {
    // Silence is a question, never a verdict: a phone that has been asleep comes back looking
    // exactly like a tunnel whose peer is gone, and tearing that one down on wake is a bug.
    let mut h = Harness::spawn(policy());
    h.connect().await;
    h.backend.answers_probes(true);

    h.backend.goes_silent(600);
    let backend = h.backend.clone();
    h.wait_for("the probe to be sent", |_| backend.probes() > 0)
        .await;

    // It answered, so nothing else happens: still connected, still one probe.
    tokio::time::sleep(policy().probe_grace * 2).await;
    assert_eq!(h.states.borrow().phase, Phase::Connected);
    assert_eq!(h.backend.probes(), 1, "one question per silence");
    assert!(h.backend.running().is_some());
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_stays_quiet_after_the_probe_is_reconnected() {
    // The device incident this comes from: the owner's peer was deleted on the server, the
    // tunnel device kept running, and the app said "connected" with no traffic for twenty
    // minutes. Nothing was watching the far side at all.
    let mut h = Harness::spawn(policy());
    h.connect().await;
    h.backend.answers_probes(false);
    let starts_before = h.backend.starts.load(Ordering::SeqCst);

    h.backend.goes_silent(600);

    // Reconnect, not stop: the ladder runs again and the tunnel comes back.
    let backend = h.backend.clone();
    h.wait_for("the tunnel to be rebuilt", |_| {
        backend.starts.load(Ordering::SeqCst) > starts_before
    })
    .await;
    assert!(h.backend.probes() >= 1, "it was asked before being judged");
}

#[tokio::test(start_paused = true)]
async fn a_down_while_already_idle_still_resolves_its_epoch() {
    // Caught by the disconnect button: with nothing to tear down the table had nothing to
    // resolve, so the caller waiting on the Down epoch waited forever and the UI stayed busy.
    let mut h = Harness::spawn(policy());
    h.wait_for_phase(Phase::Disconnected).await;

    let epoch = h.set(IntentRequest::Down).await;
    assert_eq!(h.outcome(epoch).await, CycleOutcome::Down);

    // And again: every Down gets its own answer, not just the first.
    let again = h.set(IntentRequest::Down).await;
    assert_ne!(again, epoch);
    assert_eq!(h.outcome(again).await, CycleOutcome::Down);
}

#[tokio::test(start_paused = true)]
async fn a_late_success_while_unwinding_is_torn_down_and_never_published_as_connected() {
    // The only path a late-succeeding connect can take: the intent went Down while the attempt
    // was in flight, and the attempt reports Established anyway. Its stack is taken and undone,
    // and the status never says Connected — it is written from the tables, never by an attempt.
    let mut h = Harness::spawn(policy());
    h.platform.park_attempts();

    let up_epoch = h.set(up()).await;
    h.wait_for_phase(Phase::Connecting).await;
    let down_epoch = h.set(IntentRequest::Down).await;
    h.wait_for_phase(Phase::Disconnecting).await;

    h.report(up_epoch, established(up_epoch)).await;

    assert_eq!(h.outcome(down_epoch).await, CycleOutcome::Down);
    let state = h.wait_for_phase(Phase::Disconnected).await;
    assert_ne!(
        state.last_outcome,
        Some(CycleOutcome::Connected {
            protocol: Protocol::WireGuard,
            adopted: false,
            failures: Vec::new()
        })
    );
    assert!(
        !h.states.borrow().busy,
        "nothing is in flight once the late report has been absorbed"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_attempt_unwinds_itself_and_the_actor_settles_on_down() {
    let mut h = Harness::spawn(policy());
    h.platform.park_attempts();

    h.set(up()).await;
    h.wait_for_phase(Phase::Connecting).await;
    let down_epoch = h.set(IntentRequest::Down).await;
    h.wait_for_phase(Phase::Disconnecting).await;

    // The ladder sees its token at the next checkpoint and reports Cancelled.
    h.platform.release();
    assert_eq!(h.outcome(down_epoch).await, CycleOutcome::Down);
    h.wait_for_phase(Phase::Disconnected).await;
    assert!(h.backend.running().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_stale_epochs_outcome_is_not_shown_as_the_current_one() {
    let mut h = Harness::spawn(policy());
    h.platform.park_attempts();

    // Attempt 1 is parked; a newer Up supersedes it.
    let first = h.set(up()).await;
    h.wait_for_phase(Phase::Connecting).await;
    let second = h.set(up()).await;
    h.wait_for_phase(Phase::Disconnecting).await;
    h.platform.release();

    // The superseded epoch is released as Cancelled...
    assert_eq!(h.outcome(first).await, CycleOutcome::Cancelled);
    // ...but the sticky outcome is about the intent the UI is looking at, which has none yet:
    // its attempt is the one now parked.
    let state = h
        .wait_for("the second attempt", |s| {
            s.phase == Phase::Connecting && s.epoch == second
        })
        .await;
    assert_eq!(
        state.last_outcome, None,
        "a superseded cycle's Cancelled must not stick"
    );

    h.platform.release();
    assert!(matches!(
        h.outcome(second).await,
        CycleOutcome::Connected { .. }
    ));
    let state = h.wait_for_phase(Phase::Connected).await;
    assert!(matches!(
        state.last_outcome,
        Some(CycleOutcome::Connected { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn an_attempt_task_that_panics_still_reports_and_the_cycle_ends() {
    // The attempt's report is the only thing that leaves Connecting on the success path, and
    // Unwinding has no deadline by design. A task that dies without reporting used to leave the
    // status waiting forever; its join error is now the report it failed to send.
    let mut h = Harness::spawn(policy());
    h.platform.crash_attempts();

    let epoch = h.set(up()).await;
    match h.outcome(epoch).await {
        CycleOutcome::Exhausted { failures } => {
            assert_eq!(failures.len(), 1);
            assert!(matches!(failures[0].error, AttemptError::Crashed { .. }));
        }
        other => panic!("expected the crash on record, got {other:?}"),
    }
    let state = h.wait_for_phase(Phase::Failed).await;
    assert_eq!(state.intent, IntentView::Down, "the intent is demoted");
    assert!(!state.busy);
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_attempts_self_unwind_is_judged_by_a_fresh_look_not_the_stale_one() {
    // The attempt is parked; meanwhile the world reports a tunnel (one that appeared underneath
    // us). Cancelling the attempt makes it unwind its own — empty — ladder and report. That report
    // used to be judged against the observation taken *before* the cancel, which said Running, so
    // the actor re-ran a teardown with a backend stop it had no reason for, and burnt a retry.
    let mut h = Harness::spawn(policy());
    h.platform.park_attempts();

    h.set(up()).await;
    h.wait_for_phase(Phase::Connecting).await;
    *h.backend.running.lock().unwrap() = Some(RunningTunnel {
        carrier: None,
        protocol: Protocol::WireGuard,
        generation: None,
        endpoint: "127.0.0.1:51820".into(),
        address: "10.0.0.2/32".into(),
        connected_secs: Some(1),
        params: None,
        silent_secs: Some(0),
    });
    // Let the observer see it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        h.states.borrow().phase == Phase::Connecting,
        "no observation interrupts an attempt"
    );

    let down_epoch = h.set(IntentRequest::Down).await;
    h.wait_for_phase(Phase::Disconnecting).await;
    h.platform.release();

    assert_eq!(h.outcome(down_epoch).await, CycleOutcome::Down);
    assert_eq!(
        h.backend.stops(),
        0,
        "the stale Running look must not drive a re-unwind; a fresh look decides what happens next"
    );
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_that_dies_with_no_reconnect_budget_reports_lost_gave_up_on_the_same_epoch() {
    // The outcome the UI dedups on: Connected and LostGaveUp arrive on the *same* epoch, because
    // the intent never changed. Anything keyed on the epoch alone swallows the second one.
    let mut h = Harness::spawn(Policy {
        reconnect_passes: Some(1),
        ..policy()
    });
    let epoch = h.connect().await;

    // The tunnel disappears underneath us, and nothing can bring it back.
    h.backend.refuse_starts.store(true, Ordering::SeqCst);
    *h.backend.running.lock().unwrap() = None;

    let state = h
        .wait_for("lost_gave_up", |s| {
            matches!(s.last_outcome, Some(CycleOutcome::LostGaveUp { .. }))
        })
        .await;
    assert_eq!(state.epoch, epoch, "same epoch as the Connected before it");
    assert_eq!(state.phase, Phase::Failed);
    assert_eq!(state.intent, IntentView::Down, "the intent is demoted");
}

#[tokio::test(start_paused = true)]
async fn every_caller_asking_for_a_wipe_is_answered_once_the_tunnel_is_down() {
    // A second ClearConfigs while the first was still waiting for quiescence used to replace it,
    // dropping the first caller's reply channel: that caller got "actor gone" for a wipe that
    // then happened anyway.
    let mut h = Harness::spawn(policy());
    h.connect().await;

    let (first, second) = tokio::join!(h.handle.clear_configs(), h.handle.clear_configs());
    assert_eq!(first, Ok(()));
    assert_eq!(second, Ok(()));

    let state = h.wait_for_phase(Phase::Disconnected).await;
    assert!(state.configs.available.is_empty(), "the wipe happened");
    assert!(
        h.backend.running().is_none(),
        "after the tunnel was torn down"
    );
}

/// Real clock, not paused: the persister blocks a blocking-pool thread at the gate, and the
/// paused clock does not auto-advance while a blocking task is in flight — so the "still not
/// answered" timeout below would never elapse.
#[tokio::test]
async fn a_wipe_is_acknowledged_only_once_the_store_has_actually_been_wiped() {
    // The persister runs on a blocking thread; "forgotten" used to be answered as soon as the
    // in-memory copy was empty, while the delete was still queued behind it.
    use crate::store::testing::{Gate, gated_persister};

    let gate = Gate::closed();
    let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let store =
        ConfigStore::with_persister(configs(), gated_persister(gate.clone(), writes.clone()));
    let mut h = Harness::spawn_with_store(policy(), store);
    h.connect().await;

    let handle = h.handle.clone();
    let mut cleared = std::pin::pin!(handle.clear_configs());
    // Polling is what sends the command; a second of real time is plenty for the teardown.
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut cleared)
            .await
            .is_err(),
        "not answered while the delete has not run"
    );
    let state = h.wait_for_phase(Phase::Disconnected).await;
    assert!(state.configs.available.is_empty(), "gone from memory");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut cleared)
            .await
            .is_err(),
        "still not answered once down: the delete is what is being waited for"
    );

    gate.open();
    let answer = tokio::time::timeout(Duration::from_secs(120), cleared)
        .await
        .expect("answered once the delete ran");
    assert_eq!(answer, Ok(()));
    assert_eq!(writes.lock().unwrap().last(), Some(&"delete"));
}

#[tokio::test(start_paused = true)]
async fn looks_that_went_stale_while_the_actor_was_stalled_do_not_tear_down_a_healthy_tunnel() {
    // The failure this guards against: the actor task was held for a few seconds (a keyring
    // unlock dialog, at the time), the observer kept looking once a second, and when the actor
    // resumed it replayed the backlog. Every look but the last was older than the staleness
    // window, so each read as dark — and on desktop, with no darkness grace, the second dark
    // look declared the peer lost and tore down a tunnel that had been fine the whole time.
    let mut h = Harness::spawn(policy());
    h.connect().await;
    let running = h.backend.observe().await.view;

    // Ten looks queue up while the actor cannot run: none of these sends yields to it.
    let resumed = Instant::now();
    for age in (1..=10).rev() {
        h.cmd_tx
            .try_send(Command::Observed(Box::new(Observation {
                observed_at: resumed - Duration::from_secs(age),
                view: running.clone(),
            })))
            .expect("queue has room");
    }

    // Let the actor work through the backlog.
    tokio::time::sleep(Duration::from_millis(10)).await;
    let state = h.states.borrow().clone();
    assert_eq!(state.phase, Phase::Connected, "the tunnel was never lost");
    assert!(
        state.backend_reachable,
        "and the last, fresh look is what it kept"
    );
    assert_eq!(h.backend.stops(), 0);
}

#[tokio::test(start_paused = true)]
async fn disconnecting_an_adopted_tunnel_stops_it_before_down_is_resolved() {
    // Adoption takes no rollback stack — there is nothing of ours to undo — so the teardown of an
    // adopted tunnel used to be an unwind of an empty stack: it stopped nothing, resolved Down
    // and published Disconnected while the tunnel was still up, and left row 2 to notice the
    // tunnel a second later and kill it then. On a logout that second was enough for the configs
    // and the autostart bundle to be wiped under a live tunnel.
    let mut h = Harness::spawn_adopting(
        policy(),
        RunningTunnel {
            carrier: None,
            protocol: Protocol::WireGuard,
            generation: None,
            endpoint: "127.0.0.1:51820".into(),
            address: "10.0.0.2/32".into(),
            connected_secs: Some(42),
            params: None,
            silent_secs: Some(0),
        },
    );

    let state = h
        .wait_for("the surviving tunnel to be adopted", |s| {
            s.phase == Phase::Connected
        })
        .await;
    assert!(state.adopted, "we did not start it");
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 0, "nor rebuild it");

    let down = h.set(IntentRequest::Down).await;
    assert_eq!(h.outcome(down).await, CycleOutcome::Down);
    // Read with nothing awaited in between, so this is the state at the instant Down resolved.
    assert_eq!(
        h.backend.stops(),
        1,
        "the tunnel is stopped by the teardown"
    );
    assert!(h.backend.running().is_none());
}

#[tokio::test(start_paused = true)]
async fn an_attempt_that_never_finishes_hits_its_budget_and_the_cycle_retries() {
    // Row 11 → CancelAttempt → the attempt unwinds its own ladder and reports Cancelled → U4/U5.
    // The whole path from a wedged attempt to a scheduled retry, which nothing drove end to end
    // before: the tables covered the transitions and the loop covered the routing, but the
    // deadline that starts it was only ever exercised with a budget no test could reach.
    let mut h = Harness::spawn(short_budget());
    h.platform.park_attempts();

    let epoch = h.set(up()).await;
    h.wait_for_phase(Phase::Connecting).await;

    // Nothing else can run, so the paused clock jumps to the deadline on its own: row 11 cancels
    // the attempt and waits for it to report. The token is cooperative, so the parked attempt has
    // to be let go before it can see it — which is the point of never dropping the task.
    h.wait_for_phase(Phase::Disconnecting).await;
    h.platform.release();

    let state = h.wait_for_phase(Phase::Retrying).await;
    let retry = state.retry.expect("a retry reports its countdown");
    assert_eq!(retry.pass, 2, "the first pass is spent");
    assert_eq!(retry.max, Some(2));

    // The second pass is a real attempt: let it through and the cycle ends connected.
    h.platform.park_attempts.store(false, Ordering::SeqCst);
    h.platform.release();
    assert!(matches!(
        h.outcome(epoch).await,
        CycleOutcome::Connected { .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn rebuilding_an_adopted_tunnel_stops_it_before_building_the_new_one() {
    // Changing the split rules while an adopted tunnel is up: row 16. Its rules are unknown, so
    // it cannot satisfy the request and has to go — and because adoption holds no stack, the
    // teardown has to stop the backend itself. Without that the new attempt was begun on top of
    // a tunnel that was still running.
    let mut h = Harness::spawn_adopting(
        policy(),
        RunningTunnel {
            carrier: None,
            protocol: Protocol::WireGuard,
            generation: None,
            endpoint: "127.0.0.1:51820".into(),
            address: "10.0.0.2/32".into(),
            connected_secs: Some(9),
            params: None,
            silent_secs: Some(0),
        },
    );
    let adopted = h.wait_for_phase(Phase::Connected).await;
    assert!(adopted.adopted);
    assert_eq!(adopted.params, None, "its rules are not ours to know");

    let epoch = h
        .set(IntentRequest::Up {
            order: vec![Protocol::WireGuard],
            params: TunnelParams::new(SplitMode::Exclude, vec!["org.example".into()]),
        })
        .await;
    assert!(matches!(
        h.outcome(epoch).await,
        CycleOutcome::Connected { adopted: false, .. }
    ));
    assert_eq!(h.backend.stops(), 1, "the adopted tunnel was stopped first");
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);

    let state = h
        .wait_for("the rebuilt tunnel", |s| s.params.is_some())
        .await;
    assert_eq!(
        state.params.as_ref().map(|p| p.apps.as_slice()),
        Some(["org.example".to_string()].as_slice()),
        "and the new one routes what was asked for"
    );
}

#[tokio::test(start_paused = true)]
async fn a_process_that_died_with_changes_applied_undoes_them_before_anything_else() {
    // Bootstrap's other half, which no test had driven: the journal is the only record a crashed
    // process leaves, so what it holds is undone before the actor will consider a tunnel at all.
    // The DNS entry below is the one that matters — a machine left pointing at a resolver inside
    // a tunnel that no longer exists has no working name resolution until this runs.
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::new(Journal::default_path(dir.path()));
    journal
        .write(
            StackId::next(),
            [Applied {
                step: Step::Dns {
                    iface: InterfaceName::default(),
                    snapshot: DnsSnapshot::Resolvectl,
                    if_index: None,
                },
                evidence: Evidence::Done,
            }]
            .iter(),
        )
        .unwrap();

    let mut h = Harness::spawn_recovering(policy(), journal.clone());
    h.wait_for_phase(Phase::Disconnected).await;
    assert_eq!(
        h.platform.dns_restores.load(Ordering::SeqCst),
        1,
        "what the journal recorded is undone"
    );
    assert!(
        journal.read_orphaned().unwrap().is_empty(),
        "and the journal is cleared once it has been"
    );

    // And the actor is usable afterwards rather than stuck in the recovery teardown.
    let epoch = h.connect().await;
    assert!(epoch > IntentEpoch(0));
}

#[tokio::test(start_paused = true)]
async fn endpoint_failover_unwinds_before_starting_the_next_address() {
    let backend = Arc::new(FakeBackend::default());
    backend.first_address_silent.store(true, Ordering::SeqCst);
    let platform = Arc::new(FakePlatform::new());
    let (tx, _rx) = mpsc::channel(64);
    let mut ctx = super::attempt::AttemptCtx {
        epoch: IntentEpoch(1),
        index: 0,
        protocol: Protocol::WireGuard,
        config: ProtocolConfig::WireGuard(WgConfig::from_config_str(WG_CONFIG).unwrap()),
        iface: Default::default(),
        manage_dns: true,
        params: TunnelParams::default(),
        backend: backend.clone(),
        platform: platform.clone(),
        journal: None,
        policy: policy(),
        cancel: tokio_util::sync::CancellationToken::new(),
        tx,
    };
    let resolver = floppa_net::Resolver::new(None);
    let candidates = watch::channel(vec![
        "127.0.0.1".parse().unwrap(),
        "127.0.0.2".parse().unwrap(),
    ])
    .1;
    let mut stack = crate::rollback::RollbackStack::new(None);
    super::attempt::connect_candidates(&mut ctx, &mut stack, resolver, candidates)
        .await
        .unwrap();
    assert_eq!(backend.starts.load(Ordering::SeqCst), 2);
    assert_eq!(backend.stops(), 1, "the first tunnel was rolled back");
    assert_eq!(
        platform.dns_restores.load(Ordering::SeqCst),
        1,
        "original DNS was restored before retrying"
    );
    assert_eq!(backend.running().unwrap().endpoint, "127.0.0.2:51820");
    let report =
        crate::rollback::unwind(&mut stack, None, platform.as_ref(), backend.as_ref(), 1).await;
    assert!(report.is_clean());
}

#[tokio::test(start_paused = true)]
async fn invalid_exclusions_leave_the_running_tunnel_untouched() {
    let mut h = Harness::spawn(policy());
    h.connect().await;
    let before = h.states.borrow().intent_params.clone();
    let params = TunnelParams {
        excluded_routes: vec!["not-a-network".into()],
        ..TunnelParams::default()
    };
    let result = h
        .handle
        .set_intent(IntentRequest::Up {
            order: vec![Protocol::WireGuard],
            params,
        })
        .await;
    assert!(matches!(result, Err(IntentError::InvalidRouting { .. })));
    assert_eq!(h.states.borrow().intent_params, before);
    assert!(h.backend.running().is_some());
    assert_eq!(h.backend.stops(), 0);
}

#[tokio::test]
async fn configured_connect_uses_owner_document_and_keeps_user_priority() {
    let (tx, _) = mpsc::channel(16);
    let (state_tx, _) = watch::channel(TunnelState::initial());
    let mut actor = TunnelActor::new(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePlatform::new()),
        None,
        policy(),
        ConfigStore::in_memory(configs()),
        Default::default(),
        tx,
        state_tx,
    );
    actor.settings.document.revision = 7;
    actor.settings.document.settings.protocols.mode = crate::settings::SelectionMode::Manual;
    actor.settings.document.settings.protocols.manual = Protocol::WireGuard;
    actor.settings.document.settings.routing.allow_lan = true;
    actor.settings.document.settings.recovery =
        crate::settings::RecoverySettings::Limited { rounds: 5 };
    actor
        .accept_intent(IntentRequest::Configured {
            private_routes: vec!["10.1.0.0/16".into()],
        })
        .await
        .unwrap();
    let Intent::Up(up) = &actor.intent else {
        panic!("must connect")
    };
    assert_eq!(up.order, [Protocol::WireGuard]);
    assert!(up.params.as_ref().unwrap().allow_lan);
    assert_eq!(up.params.as_ref().unwrap().private_routes, ["10.1.0.0/16"]);
    assert_eq!(actor.policy.reconnect_passes, Some(5));
    assert_eq!(actor.settings.intent_revision, Some(7));
    actor.status = Status::Retrying {
        cycle: Cycle::start(up, &actor.policy).unwrap(),
        resume_at: Instant::now(),
    };
    actor.link = Link::Offline;
    assert_eq!(
        actor.deadline(),
        None,
        "offline waiting must not spin on an expired timer"
    );
    actor.link = Link::Online;
    assert!(actor.deadline().is_some());
    actor.accept_intent(IntentRequest::Down).await.unwrap();
    assert_eq!(actor.settings.intent_revision, None);
}

#[tokio::test]
async fn settings_save_roundtrips_through_actor_and_rejects_stale_editor() {
    let dir = tempfile::tempdir().unwrap();
    let mut store =
        crate::settings::SettingsStore::new(dir.path().join("settings.json"), Default::default());
    let doc = store.replace(0, Default::default()).unwrap();
    let (tx, rx) = mpsc::channel(16);
    let (state_tx, state_rx) = watch::channel(TunnelState::initial());
    let handle = TunnelHandle::new(tx.clone(), state_rx);
    let mut actor = TunnelActor::new(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePlatform::new()),
        None,
        policy(),
        ConfigStore::in_memory(Default::default()),
        Default::default(),
        tx,
        state_tx,
    );
    actor.settings_store = Some(store);
    actor.settings.document = doc;
    let task = tokio::spawn(actor.run(rx));
    let mut settings = handle.get_settings().await.unwrap().document.settings;
    settings.recovery = crate::settings::RecoverySettings::Limited { rounds: 9 };
    let saved = handle.update_settings(1, settings.clone()).await.unwrap();
    assert_eq!(saved.document.revision, 2);
    assert_eq!(saved.intent_revision, None);
    assert!(matches!(
        handle.update_settings(1, settings.clone()).await,
        Err(crate::settings::SettingsFault::Conflict {
            expected: 1,
            actual: 2
        })
    ));
    assert_eq!(
        handle.get_settings().await.unwrap().document.settings,
        settings
    );
    task.abort();
}

#[tokio::test]
async fn temporary_profile_is_not_imported_or_remembered_and_invalid_input_preserves_it() {
    let (tx, _) = mpsc::channel(16);
    let (state_tx, _) = watch::channel(TunnelState::initial());
    let mut actor = TunnelActor::new(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePlatform::new()),
        None,
        policy(),
        ConfigStore::in_memory(Default::default()),
        Default::default(),
        tx,
        state_tx,
    );
    actor
        .accept_intent(IntentRequest::Temporary {
            config: WG_CONFIG.into(),
            private_routes: vec![],
        })
        .await
        .unwrap();
    assert!(actor.configs.available().is_empty());
    assert!(actor.temporary_config.is_some());
    actor.exec(super::Effect::RememberWinner(Protocol::WireGuard));
    assert_eq!(actor.configs.preferred(), None);
    assert_eq!(actor.settings.intent_revision, None);
    let epoch = actor.intent.epoch();
    assert!(
        actor
            .accept_intent(IntentRequest::Temporary {
                config: "broken".into(),
                private_routes: vec![]
            })
            .await
            .is_err()
    );
    assert_eq!(actor.intent.epoch(), epoch);
    assert!(actor.temporary_config.is_some());
    actor.accept_intent(IntentRequest::Down).await.unwrap();
    assert!(actor.temporary_config.is_none());
}

#[tokio::test(start_paused = true)]
async fn offline_live_tunnel_waits_without_spending_budget_and_can_be_cancelled() {
    let mut h = Harness::spawn(policy());
    h.connect().await;
    let starts = h.backend.starts.load(Ordering::SeqCst);
    let stops = h.backend.stops();
    h.handle.report_link(Link::Offline).await;
    let state = h.wait_for_phase(Phase::Retrying).await;
    assert_eq!(state.link, Link::Offline);
    assert!(state.cancellable);
    h.backend.goes_silent(600);
    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), starts);
    assert_eq!(h.backend.stops(), stops);
    assert_eq!(h.states.borrow().intent, IntentView::Up);
    let down = h.set(IntentRequest::Down).await;
    assert_eq!(h.outcome(down).await, CycleOutcome::Down);
    h.handle.report_link(Link::Online).await;
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), starts);
    assert_eq!(h.states.borrow().phase, Phase::Disconnected);
}

#[tokio::test(start_paused = true)]
async fn corrupt_recovery_evidence_blocks_connect_and_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = Journal::default_path(dir.path());
    std::fs::write(&path, b"broken evidence").unwrap();
    let mut h = Harness::spawn_recovering(policy(), Journal::new(&path));
    h.wait_for_phase(Phase::NeedsAttention).await;
    assert!(matches!(
        h.handle.set_intent(up()).await,
        Err(IntentError::RecoveryUnavailable { .. })
    ));
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(path).unwrap(), b"broken evidence");
    h.handle.set_intent(IntentRequest::Down).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn journal_failure_after_startup_prevents_starting_a_transport() {
    let dir = tempfile::tempdir().unwrap();
    let path = Journal::default_path(dir.path());
    let mut h = Harness::spawn_recovering(policy(), Journal::new(&path));
    h.wait_for_phase(Phase::Disconnected).await;
    // Deterministic I/O failure, including when tests run as root.
    std::fs::create_dir(&path).unwrap();
    let epoch = h.set(up()).await;
    let CycleOutcome::Exhausted { failures } = h.outcome(epoch).await else {
        panic!("journal failure must terminate the cycle");
    };
    assert_eq!(failures.len(), 1);
    assert!(matches!(
        failures[0].error,
        AttemptError::PlatformUnavailable { .. }
    ));
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 0);
    assert!(path.is_dir());
}

#[tokio::test(start_paused = true)]
async fn shared_platform_recovery_does_not_read_a_previous_users_journal() {
    let dir = tempfile::tempdir().unwrap();
    let path = Journal::default_path(dir.path());
    std::fs::write(&path, b"untrusted user journal").unwrap();
    let mut h = Harness::spawn_recovering(policy(), Journal::new(&path));
    // No task has been polled yet on this single-thread runtime.
    h.platform.shared_recovery.store(true, Ordering::SeqCst);
    h.wait_for_phase(Phase::Disconnected).await;
    assert_eq!(h.platform.shared_recoveries.load(Ordering::SeqCst), 1);
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(path).unwrap(), b"untrusted user journal");
}

#[tokio::test]
async fn saving_routes_rebuilds_active_tunnel_and_reports_applied_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut store =
        crate::settings::SettingsStore::new(dir.path().join("settings.json"), Default::default());
    let document = store.replace(0, Default::default()).unwrap();
    let mut h = Harness::spawn_custom(
        policy(),
        ConfigStore::in_memory(configs()),
        None,
        None,
        |actor| {
            actor.settings_store = Some(store);
            actor.settings.document = document;
        },
    );
    h.set(IntentRequest::Configured {
        private_routes: vec![],
    })
    .await;
    h.wait_for_phase(Phase::Connected).await;
    assert_eq!(h.states.borrow().applied_revision, Some(1));
    let mut settings = h.handle.get_settings().await.unwrap().document.settings;
    settings.routing.allow_lan = true;
    h.handle.update_settings(1, settings).await.unwrap();
    let state = h
        .wait_for("new settings applied", |s| s.applied_revision == Some(2))
        .await;
    assert_eq!(state.settings_revision, 2);
    assert!(state.params.unwrap().allow_lan);
    assert!(h.backend.stops() > 0);
    let mut settings = h.handle.get_settings().await.unwrap().document.settings;
    settings.protocols.mode = crate::settings::SelectionMode::Manual;
    settings.protocols.manual = Protocol::Vless;
    h.handle.update_settings(2, settings).await.unwrap();
    let state = h
        .wait_for("unavailable protocol rejected", |s| {
            s.phase == Phase::Failed
        })
        .await;
    assert_eq!(state.settings_revision, 3);
    assert_eq!(state.applied_revision, None);
    assert!(state.settings_apply_error.is_some());
    assert!(h.backend.running().is_none());
}

#[tokio::test]
async fn explicit_disconnect_and_owner_shutdown_have_distinct_durable_intents() {
    let dir = tempfile::tempdir().unwrap();
    let (writer, _) = crate::runtime_intent::RuntimeWriter::open(
        dir.path().into(),
        Some("test-boot".into()),
        Arc::new(()),
    )
    .unwrap();
    let mut h = Harness::spawn_custom(
        policy(),
        ConfigStore::in_memory(configs()),
        None,
        None,
        |actor| actor.runtime = Some(writer),
    );
    h.set(IntentRequest::Configured {
        private_routes: vec![],
    })
    .await;
    assert!(crate::autostart::load(dir.path()).unwrap().desired_up);
    h.wait_for_phase(Phase::Connected).await;
    h.set(IntentRequest::Suspend).await;
    h.wait_for_phase(Phase::Disconnected).await;
    assert!(crate::autostart::load(dir.path()).unwrap().desired_up);
    h.set(IntentRequest::Down).await;
    assert!(!crate::autostart::load(dir.path()).unwrap().desired_up);
}

#[tokio::test]
async fn restored_intent_survives_startup_network_recovery() {
    let mut h = Harness::spawn_custom(
        policy(),
        ConfigStore::in_memory(configs()),
        None,
        None,
        |actor| {
            actor.resume_request = Some(IntentRequest::Configured {
                private_routes: vec![],
            });
            actor.resume_protocol = Some(Protocol::WireGuard);
        },
    );
    h.platform.shared_recovery.store(true, Ordering::SeqCst);
    h.wait_for_phase(Phase::Connected).await;
    assert_eq!(h.platform.shared_recoveries.load(Ordering::SeqCst), 1);
    assert_eq!(h.states.borrow().protocol, Some(Protocol::WireGuard));
    h.set(IntentRequest::Down).await;
    h.wait_for_phase(Phase::Disconnected).await;
}

#[tokio::test(start_paused = true)]
async fn classified_candidate_failures_retry_only_network_errors_after_rollback() {
    for (error, retry) in [
        (
            BackendError::EndpointUnavailable {
                detail: "connection refused".into(),
            },
            true,
        ),
        (
            BackendError::ConnectionRejected {
                detail: "untrusted certificate".into(),
            },
            false,
        ),
        (
            BackendError::ConnectionRejected {
                detail: "HTTP 401".into(),
            },
            false,
        ),
        (
            BackendError::PermissionDenied {
                detail: "SO_MARK denied".into(),
            },
            false,
        ),
    ] {
        let backend = Arc::new(FakeBackend::default());
        *backend.first_start_error.lock().unwrap() = Some(error.clone());
        let platform = Arc::new(FakePlatform::new());
        let (tx, _rx) = mpsc::channel(64);
        let mut ctx = super::attempt::AttemptCtx {
            epoch: IntentEpoch(1),
            index: 0,
            protocol: Protocol::WireGuard,
            config: ProtocolConfig::WireGuard(WgConfig::from_config_str(WG_CONFIG).unwrap()),
            iface: Default::default(),
            manage_dns: true,
            params: TunnelParams::default(),
            backend: backend.clone(),
            platform: platform.clone(),
            journal: None,
            policy: policy(),
            cancel: tokio_util::sync::CancellationToken::new(),
            tx,
        };
        let candidates = watch::channel(vec![
            "127.0.0.1".parse().unwrap(),
            "127.0.0.2".parse().unwrap(),
        ])
        .1;
        let mut stack = crate::rollback::RollbackStack::new(None);
        let result = super::attempt::connect_candidates(
            &mut ctx,
            &mut stack,
            floppa_net::Resolver::new(None),
            candidates,
        )
        .await;
        if retry {
            result.unwrap();
            assert_eq!(backend.starts.load(Ordering::SeqCst), 2);
            assert_eq!(backend.stops(), 1, "rollback precedes next candidate");
            assert_eq!(backend.running().unwrap().endpoint, "127.0.0.2:51820");
        } else {
            let failure = result.unwrap_err();
            assert_eq!(failure, AttemptError::Backend { error });
            assert!(failure.is_fatal_for_cycle());
            assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
        }
        let report =
            crate::rollback::unwind(&mut stack, None, platform.as_ref(), backend.as_ref(), 1).await;
        assert!(report.is_clean());
        assert!(backend.running().is_none());
    }
}

#[tokio::test]
async fn foldfin_uses_provisioned_endpoints_without_mutating_stored_order() {
    for rejected in [false, true] {
        let config = ProtocolConfig::parse(
            &serde_json::json!({
                "protocol": "foldfin", "config": {
                    "version": 2, "endpoints": ["127.0.0.1:8443", "127.0.0.2:9443"],
                    "server_name": "vpn.example", "token": "0123456789abcdef0123456789abcdef",
                    "transport": "h2_only", "network": {
                        "revision": 1, "addresses": ["192.0.2.2/32"], "peers": ["192.0.2.1"],
                        "routes": ["192.0.2.1/32"], "dns": [], "mtu": 1280
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let original = serde_json::to_string(&config).unwrap();
        let backend = Arc::new(FakeBackend::default());
        backend.answers_probes(true);
        *backend.first_start_error.lock().unwrap() = Some(if rejected {
            BackendError::ConnectionRejected {
                detail: "HTTP 401".into(),
            }
        } else {
            BackendError::EndpointUnavailable {
                detail: "connection refused".into(),
            }
        });
        let platform = Arc::new(FakePlatform::new());
        let (tx, _rx) = mpsc::channel(64);
        let mut ctx = super::attempt::AttemptCtx {
            epoch: IntentEpoch(1),
            index: 0,
            protocol: Protocol::Foldfin,
            config: config.clone(),
            iface: Default::default(),
            manage_dns: true,
            params: TunnelParams::default(),
            backend: backend.clone(),
            platform: platform.clone(),
            journal: None,
            policy: policy(),
            cancel: tokio_util::sync::CancellationToken::new(),
            tx,
        };
        let mut stack = crate::rollback::RollbackStack::new(None);
        let result = super::attempt::ladder(&mut ctx, &mut stack).await;
        if rejected {
            assert!(result.unwrap_err().is_fatal_for_cycle());
            assert_eq!(backend.starts.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(result.unwrap().server_endpoint, "127.0.0.2:9443");
            assert_eq!(backend.running().unwrap().endpoint, "127.0.0.2:9443");
            assert_eq!(backend.starts.load(Ordering::SeqCst), 2);
            assert_eq!(backend.stops(), 1);
            let ProtocolConfig::Foldfin(selected) = &ctx.config else {
                unreachable!()
            };
            let client = selected.client_config().unwrap();
            assert_eq!(client.authority, "127.0.0.2:9443");
            assert_eq!(client.server_name, "vpn.example");
        }
        assert_eq!(serde_json::to_string(&config).unwrap(), original);
        assert!(
            crate::rollback::unwind(&mut stack, None, platform.as_ref(), backend.as_ref(), 1)
                .await
                .is_clean()
        );
    }
}

async fn foldfin_harness(rounds: Option<u32>) -> Harness {
    let mut store = ConfigStore::in_memory(Default::default());
    store
        .import(
            &serde_json::json!({"protocol":"foldfin","config": {
                "version":2,"endpoints":["127.0.0.1:8443"],"server_name":"localhost",
                "token":"0123456789abcdef0123456789abcdef","transport":"h2_only",
                "network":{"revision":1,"addresses":["192.0.2.2/32"],"peers":["192.0.2.1"],
                "routes":["192.0.2.1/32"],"dns":["192.0.2.1"],"mtu":1280}
            }})
            .to_string(),
        )
        .unwrap();
    let mut h = Harness::spawn_with_store(
        Policy {
            poll_active: Duration::from_millis(10),
            backoff_base: Duration::from_millis(20),
            backoff_max: Duration::from_millis(20),
            reconnect_passes: rounds,
            attempt_budget: Duration::from_millis(500),
            ..policy()
        },
        store,
    );
    h.backend.answers_probes(true);
    let epoch = h
        .set(IntentRequest::Up {
            order: vec![Protocol::Foldfin],
            params: TunnelParams::default(),
        })
        .await;
    assert!(matches!(
        h.outcome(epoch).await,
        CycleOutcome::Connected { .. }
    ));
    h.wait_for_phase(Phase::Connected).await;
    h
}
fn lose_carrier(h: &Harness) {
    h.backend.running.lock().unwrap().as_mut().unwrap().carrier = Some(CarrierHealth::Lost);
}

#[tokio::test]
async fn carrier_retries_retain_platform_state_and_ignore_pre_recovery_observations() {
    let mut h = foldfin_harness(Some(3)).await;
    let serial = h.states.borrow().outcome_serial;
    h.backend.recovery_failures.store(1, Ordering::SeqCst);
    lose_carrier(&h);
    let stale = h.backend.observe().await;
    h.wait_for("recovered", |s| {
        s.phase == Phase::Connected && s.outcome_serial > serial
    })
    .await;
    assert_eq!(h.backend.recoveries.load(Ordering::SeqCst), 2);
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(h.backend.stops(), 0);
    assert_eq!(h.platform.dns_restores.load(Ordering::SeqCst), 0);
    h.cmd_tx
        .send(Command::Observed(Box::new(stale)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.backend.recoveries.load(Ordering::SeqCst), 2);
    let epoch = h.set(IntentRequest::Down).await;
    assert!(matches!(h.outcome(epoch).await, CycleOutcome::Down));
    assert_eq!(h.backend.stops(), 1);
    assert_eq!(h.platform.dns_restores.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelling_carrier_recovery_joins_before_rollback() {
    let mut h = foldfin_harness(None).await;
    h.backend.recovery_blocked.store(true, Ordering::SeqCst);
    lose_carrier(&h);
    let state = h.wait_for_phase(Phase::Retrying).await;
    assert_eq!(state.protocol, Some(Protocol::Foldfin));
    assert_eq!(state.assigned_ip.as_deref(), Some("192.0.2.2/32"));
    assert_eq!(h.backend.stops(), 0);
    let epoch = h.set(IntentRequest::Down).await;
    assert!(matches!(h.outcome(epoch).await, CycleOutcome::Down));
    assert!(!h.backend.recovery_active.load(Ordering::SeqCst));
    assert_eq!(h.backend.stops(), 1);
}

#[tokio::test]
async fn carrier_rejection_and_budget_exhaustion_stop_without_rebuilding_tun() {
    for rejected in [true, false] {
        let mut h = foldfin_harness(Some(2)).await;
        h.backend
            .recovery_rejected
            .store(rejected, Ordering::SeqCst);
        h.backend.recovery_failures.store(10, Ordering::SeqCst);
        lose_carrier(&h);
        let state = h
            .wait_for("recovery exhausted", |s| {
                matches!(
                    s.last_outcome,
                    Some(CycleOutcome::Exhausted { .. } | CycleOutcome::LostGaveUp { .. })
                ) && !s.busy
            })
            .await;
        assert_eq!(state.intent, IntentView::Down);
        assert_eq!(
            h.backend.recoveries.load(Ordering::SeqCst),
            if rejected { 1 } else { 2 }
        );
        assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);
        assert_eq!(h.backend.stops(), 1);
    }
}

#[tokio::test]
async fn offline_carrier_recovery_keeps_tun_and_waits_for_link() {
    let mut h = foldfin_harness(Some(1)).await;
    let serial = h.states.borrow().outcome_serial;
    h.handle.report_link(Link::Offline).await;
    lose_carrier(&h);
    h.wait_for_phase(Phase::Retrying).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.backend.recoveries.load(Ordering::SeqCst), 0);
    assert_eq!(h.backend.stops(), 0);
    h.handle.report_link(Link::Online).await;
    h.wait_for("recovered online", |s| {
        s.phase == Phase::Connected && s.outcome_serial > serial
    })
    .await;
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);
    let epoch = h.set(IntentRequest::Down).await;
    h.outcome(epoch).await;
}

#[tokio::test]
async fn carrier_timeout_joins_before_final_rollback() {
    let mut h = foldfin_harness(Some(1)).await;
    h.backend.recovery_blocked.store(true, Ordering::SeqCst);
    lose_carrier(&h);
    let state = h
        .wait_for("carrier timeout", |s| {
            matches!(s.last_outcome, Some(CycleOutcome::LostGaveUp { .. })) && !s.busy
        })
        .await;
    assert_eq!(state.intent, IntentView::Down);
    assert!(!h.backend.recovery_active.load(Ordering::SeqCst));
    assert_eq!(h.backend.recoveries.load(Ordering::SeqCst), 1);
    assert_eq!(h.backend.stops(), 1);
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn new_intent_cancels_carrier_recovery_before_reconfiguration() {
    let mut h = foldfin_harness(None).await;
    h.backend.recovery_blocked.store(true, Ordering::SeqCst);
    lose_carrier(&h);
    h.wait_for_phase(Phase::Retrying).await;
    let params = TunnelParams {
        allow_lan: true,
        ..TunnelParams::default()
    };
    let epoch = h
        .set(IntentRequest::Up {
            order: vec![Protocol::Foldfin],
            params,
        })
        .await;
    assert!(matches!(
        h.outcome(epoch).await,
        CycleOutcome::Connected { .. }
    ));
    assert!(!h.backend.recovery_active.load(Ordering::SeqCst));
    assert_eq!(h.backend.stops(), 1);
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 2);
    let epoch = h.set(IntentRequest::Down).await;
    assert!(matches!(h.outcome(epoch).await, CycleOutcome::Down));
}

#[tokio::test]
async fn compatible_region_change_advances_revision_without_restarting_tunnel() {
    let dir = tempfile::tempdir().unwrap();
    let mut store =
        crate::settings::SettingsStore::new(dir.path().join("settings.json"), Default::default());
    let document = store.replace(0, Default::default()).unwrap();
    let mut h = Harness::spawn_custom(
        policy(),
        ConfigStore::in_memory(configs()),
        None,
        None,
        |actor| {
            actor.settings_store = Some(store);
            actor.settings.document = document;
        },
    );
    h.set(IntentRequest::Configured {
        private_routes: vec![],
    })
    .await;
    h.wait_for_phase(Phase::Connected).await;
    h.cmd_tx
        .send(Command::Observed(Box::new(h.backend.observe().await)))
        .await
        .unwrap();
    let mut settings = h.handle.get_settings().await.unwrap().document.settings;
    settings.protocols.region_excludes_vless = true;
    h.handle.update_settings(1, settings).await.unwrap();
    let state = h
        .wait_for("compatible intent applied", |s| {
            s.applied_revision == Some(2)
        })
        .await;
    assert_eq!(state.settings_revision, 2);
    assert_eq!(h.backend.starts.load(Ordering::SeqCst), 1);
    assert_eq!(h.backend.stops(), 0);
}
