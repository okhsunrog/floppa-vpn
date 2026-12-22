//! Foldfin engine adapter. Host networking and reconnect policy stay in the actor.
use crate::{
    backend::BackendError,
    diagnostics::{self, Attempt},
    foldfin_config::{FoldfinVpnConfig, TransportPolicy},
};
use foldfin::{
    auto::{Auto, Protocol},
    client::Client,
    error::{Error, LossKind},
    packet::PacketDevice,
    session::{Carrier, Event, Session},
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::net::TcpSocket;

pub(crate) struct FoldfinTunnel {
    session: Session,
    trace: Option<Arc<Attempt>>,
    config: FoldfinVpnConfig,
    active_endpoint: String,
    last_address: SocketAddr,
    slot_wait: Option<Instant>,
    selector: Option<(SocketAddr, Auto)>,
    active: Option<Protocol>,
    underlay: Arc<dyn crate::underlay::Underlay>,
    started: Instant,
    last_probe: Mutex<Option<Instant>>,
}
fn error(error: impl std::fmt::Display) -> BackendError {
    BackendError::Engine {
        detail: format!("Foldfin: {error}"),
    }
}

fn connection_error(cause: foldfin::error::Error) -> BackendError {
    if let Error::Io(ref io) = cause
        && io.kind() == std::io::ErrorKind::PermissionDenied
    {
        return BackendError::PermissionDenied {
            detail: io.to_string(),
        };
    }
    let detail = format!("Foldfin: {cause}");
    if cause.permits_transport_fallback() {
        BackendError::EndpointUnavailable { detail }
    } else {
        BackendError::ConnectionRejected { detail }
    }
}
fn timeout_error(_: tokio::time::error::Elapsed) -> BackendError {
    connection_error(foldfin::error::Error::Timeout("connection attempt"))
}

fn socket_error(cause: std::io::Error) -> BackendError {
    if cause.kind() == std::io::ErrorKind::PermissionDenied {
        BackendError::PermissionDenied {
            detail: cause.to_string(),
        }
    } else {
        error(cause)
    }
}

// Socket preparation belongs to this service generation. A local preparation
// failure must never be treated as a retryable network outage.
fn preparation(cause: std::io::Error) -> Error {
    if cause.kind() == std::io::ErrorKind::PermissionDenied {
        Error::Io(cause)
    } else {
        Error::InvalidConfig(format!("socket preparation failed: {cause}"))
    }
}

struct Stage<'a> {
    attempt: &'a Attempt,
    name: &'static str,
    kind: Protocol,
    start: Instant,
    complete: bool,
}
impl<'a> Stage<'a> {
    fn new(attempt: &'a Attempt, name: &'static str, kind: Protocol) -> Self {
        Self {
            attempt,
            name,
            kind,
            start: Instant::now(),
            complete: false,
        }
    }
    fn end<T>(mut self, result: foldfin::error::Result<T>) -> foldfin::error::Result<T> {
        self.complete = true;
        self.attempt.record(
            self.name,
            result.as_ref().err().map_or("ok", diagnostics::reason),
            self.start.elapsed(),
            Some(self.kind),
        );
        result
    }
}
impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.complete {
            self.attempt.record(
                self.name,
                "interrupted",
                self.start.elapsed(),
                Some(self.kind),
            );
        }
    }
}

async fn dial(
    trace: &Arc<Attempt>,
    protocol: Protocol,
    config: &FoldfinVpnConfig,
    endpoint: SocketAddr,
    underlay: &dyn crate::underlay::Underlay,
) -> foldfin::error::Result<Carrier> {
    let mut tuning = config.tuning().client();
    trace.install(protocol, &mut tuning);
    let client = config.client_config()?;
    match protocol {
        Protocol::H2 => {
            let socket = if endpoint.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            Stage::new(trace, "prepare_socket", protocol)
                .end(underlay.prepare_tcp(&socket).map_err(preparation))?;
            let tcp = Stage::new(trace, "tcp", protocol)
                .end(socket.connect(endpoint).await.map_err(Error::Io))?;
            Ok(Stage::new(trace, "tls_h2", protocol)
                .end(Client::connect_over_with_config(client, tcp, tuning).await)?
                .into())
        }
        Protocol::H3 => {
            let bind = if endpoint.is_ipv4() {
                "0.0.0.0:0"
            } else {
                "[::]:0"
            };
            let socket = std::net::UdpSocket::bind(bind)?;
            socket.set_nonblocking(true)?;
            Stage::new(trace, "prepare_socket", protocol)
                .end(underlay.prepare_udp(&socket).map_err(preparation))?;
            if let Err(error) = foldfin::h3_transport::tune_udp_socket(&socket) {
                tracing::debug!(%error, "using OS UDP buffer limits");
            }
            Ok(Stage::new(trace, "quic_tls_h3", protocol)
                .end(
                    foldfin::h3_client::Client::connect_over_with_config(
                        client, socket, endpoint, tuning,
                    )
                    .await,
                )?
                .into())
        }
    }
}

impl FoldfinTunnel {
    pub(crate) async fn start(
        config: &FoldfinVpnConfig,
        endpoint: SocketAddr,
        device: PacketDevice,
        underlay: Arc<dyn crate::underlay::Underlay>,
    ) -> Result<Self, BackendError> {
        let session = Session::new(config.policy(), device).map_err(error)?;
        let mut tunnel = Self {
            session,
            trace: None,
            config: config.clone(),
            active_endpoint: config.endpoint().to_owned(),
            last_address: endpoint,
            slot_wait: None,
            underlay,
            selector: None,
            active: None,
            started: Instant::now(),
            last_probe: Mutex::new(None),
        };
        if let Err(cause) = tunnel.attach(config, endpoint, false).await {
            let _ = tunnel.session.stop().await;
            return Err(cause);
        }
        Ok(tunnel)
    }

    async fn attach(
        &mut self,
        config: &FoldfinVpnConfig,
        endpoint: SocketAddr,
        recovering: bool,
    ) -> Result<(), BackendError> {
        if let Some(old) = self.trace.take() {
            old.finish("replaced");
        }
        let trace = self
            .trace
            .insert(Attempt::begin(config, endpoint.is_ipv6()))
            .clone();
        let trace = &trace;
        let started = Instant::now();
        let underlay = self.underlay.as_ref();
        let session = &mut self.session;
        let active = tokio::time::timeout(foldfin::DEADLINE, async {
            match config.transport() {
                TransportPolicy::H2Only | TransportPolicy::H3Only => {
                    let protocol = if config.transport() == TransportPolicy::H2Only {
                        Protocol::H2
                    } else {
                        Protocol::H3
                    };
                    let carrier = dial(trace, protocol, config, endpoint, underlay).await?;
                    Stage::new(trace, "connect_ip", protocol)
                        .end(session.recover(carrier).await)?;
                    Ok(protocol)
                }
                TransportPolicy::Auto => {
                    let cold = self
                        .selector
                        .as_ref()
                        .is_none_or(|(addr, _)| *addr != endpoint);
                    // Floppa's cold-start contract forbids a TCP dial after a
                    // QUIC certificate or protection failure. Establish QUIC
                    // first, then let Foldfin compare the two carrier probes.
                    let mut initial = None;
                    if cold {
                        let udp = tokio::time::timeout(
                            Duration::from_secs(2),
                            dial(trace, Protocol::H3, config, endpoint, underlay),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            trace.record(
                                "quic_tls_h3",
                                "timeout",
                                started.elapsed(),
                                Some(Protocol::H3),
                            );
                            Err(Error::Timeout("QUIC handshake"))
                        });
                        initial = Some(match udp {
                            Err(cause) if !cause.permits_transport_fallback() => return Err(cause),
                            other => other,
                        });
                        self.selector = Some((endpoint, Auto::default()));
                    }
                    let (_, selector) = self
                        .selector
                        .as_mut()
                        .expect("selector initialized for endpoint");
                    let observer = trace.clone();
                    selector.observe(move |observation| observer.observe(observation));
                    selector
                        .attach(session, |kind| {
                            let prepared = if kind == Protocol::H3 {
                                initial.take()
                            } else {
                                None
                            };
                            async move {
                                if let Some(result) = prepared {
                                    result
                                } else {
                                    dial(trace, kind, config, endpoint, underlay).await
                                }
                            }
                        })
                        .await
                }
            }
        })
        .await
        .map_err(|e| {
            trace.record("attach", "timeout", started.elapsed(), None);
            timeout_error(e)
        })?
        .map_err(|e| {
            trace.record("attach", diagnostics::reason(&e), started.elapsed(), None);
            if draining_slot(
                &e,
                recovering && config.endpoint() == self.active_endpoint,
                &mut self.slot_wait,
            ) {
                return BackendError::EndpointUnavailable {
                    detail: "Foldfin: previous VPN slot still active".into(),
                };
            }
            connection_error(e)
        })?;
        trace.ready(active, session.payload_reader());
        self.active = Some(active);
        tracing::info!(carrier = ?active, queue = ?config.tuning().queue, "Foldfin carrier attached");
        Ok(())
    }

    pub(crate) fn transport(&self) -> Option<Protocol> {
        self.active
            .filter(|_| matches!(self.session.snapshot(), Event::Running))
    }

    /// The actor already observed carrier loss before requesting this attempt.
    /// Let the engine classify and join the failed session, retaining the TUN
    /// and the per-endpoint cooldown. A host network change clears that history.
    pub(crate) async fn recover(&mut self) -> Result<(), BackendError> {
        self.note_loss();
        if matches!(self.session.snapshot(), Event::CarrierLost { .. })
            && let Some(kind) = self.active.take()
        {
            // Fixed transport policies must join and classify the failure too.
            // The temporary selector is never asked to dial.
            let mut fixed = Auto::default();
            let selector = self.selector.as_mut().map_or(&mut fixed, |(_, s)| s);
            *self.last_probe.lock().unwrap() = None;
            selector
                .watch(&mut self.session, kind)
                .await
                .inspect_err(|e| diagnostics::note("carrier_error", diagnostics::reason(e)))
                .map_err(connection_error)?;
        } else {
            self.session.underlay_changed().await;
            self.active = None;
            *self.last_probe.lock().unwrap() = None;
        }
        self.reattach().await
    }

    pub(crate) fn service_generation(&self) -> Option<u64> {
        self.underlay.service_generation()
    }

    pub(crate) async fn network_changed(&mut self) -> Result<(), BackendError> {
        self.invalidate_carrier().await;
        self.reattach().await
    }

    async fn reattach(&mut self) -> Result<(), BackendError> {
        let resolver = floppa_net::resolver();
        let mut last = BackendError::EndpointUnavailable {
            detail: "no usable Foldfin endpoint".into(),
        };
        let provisioned = self.config.clone();
        for config in provisioned.endpoint_candidates() {
            let (host, port) = floppa_net::split_endpoint(config.endpoint()).map_err(error)?;
            let identity =
                crate::state::ProtocolConfig::Foldfin(config.clone()).endpoint_cache_identity();
            let dns = Instant::now();
            let addresses = match self
                .underlay
                .clone()
                .resolve(host.clone(), identity.clone())
                .await
            {
                Ok(addresses) if !addresses.is_empty() => {
                    diagnostics::event("resolve", "ok", dns.elapsed());
                    addresses
                }
                Ok(_) => {
                    diagnostics::event("resolve", "failed", dns.elapsed());
                    continue;
                }
                Err(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => {
                    diagnostics::event("resolve", "permission", dns.elapsed());
                    return Err(socket_error(cause));
                }
                Err(cause)
                    if config.endpoint() == self.active_endpoint
                        && matches!(
                            cause.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::TimedOut
                        ) =>
                {
                    // The previous socket address is scoped to this session.
                    // Dial still prepares a new socket on the current underlay.
                    diagnostics::event("resolve", "last_known", dns.elapsed());
                    vec![self.last_address.ip()]
                }
                Err(cause) => {
                    diagnostics::event("resolve", "failed", dns.elapsed());
                    last = BackendError::EndpointUnavailable {
                        detail: format!("Foldfin endpoint DNS: {cause}"),
                    };
                    continue;
                }
            };
            for ip in addresses {
                let endpoint = SocketAddr::new(ip, port);
                let result = match self.attach(&config, endpoint, true).await {
                    Ok(()) => self.probe().await,
                    Err(cause) => Err(cause),
                };
                match result {
                    Ok(()) => {
                        self.active_endpoint = config.endpoint().to_owned();
                        self.last_address = endpoint;
                        self.slot_wait = None;
                        if host.parse::<std::net::IpAddr>().is_err() {
                            resolver.remember(&identity, ip).await;
                        }
                        return Ok(());
                    }
                    Err(cause) => {
                        // Drain the failed candidate before another may own the same device.
                        self.session.underlay_changed().await;
                        self.active = None;
                        if !matches!(cause, BackendError::EndpointUnavailable { .. }) {
                            return Err(cause);
                        }
                        resolver.failed(&identity, ip);
                        last = cause;
                    }
                }
            }
        }
        Err(last)
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.active_endpoint
    }

    fn note_loss(&self) {
        if let Some(t) = &self.trace {
            t.lost(loss_code(self.session.loss_kind()));
        }
    }
    pub(crate) fn carrier_health(&self) -> crate::actor::types::CarrierHealth {
        use crate::actor::types::CarrierHealth;
        match self.session.snapshot() {
            Event::Running => CarrierHealth::Ready,
            Event::Preparing | Event::Recovering => CarrierHealth::Preparing,
            Event::CarrierLost { .. } | Event::Closed => {
                self.note_loss();
                CarrierHealth::Lost
            }
        }
    }

    pub(crate) async fn invalidate_carrier(&mut self) {
        if let Some(t) = &self.trace {
            t.lost("network_changed");
        }
        self.selector = None;
        self.active = None;
        self.session.underlay_changed().await;
        *self.last_probe.lock().unwrap() = None;
    }

    pub(crate) fn stats(&self) -> foldfin::stats::TrafficStats {
        if let Some(t) = &self.trace {
            t.poll(None);
        }
        self.session.stats()
    }
    pub(crate) fn duration(&self) -> Duration {
        self.started.elapsed()
    }
    pub(crate) fn last_rx(&self) -> Option<Duration> {
        self.stats().since_last_rx_payload
    }
    fn last_evidence(&self) -> Option<Duration> {
        let payload = self.stats().since_last_rx_payload;
        let probe = self.last_probe.lock().unwrap().map(|t| t.elapsed());
        match (payload, probe) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
    pub(crate) fn silence(&self) -> Duration {
        self.last_evidence().unwrap_or_else(|| self.duration())
    }
    pub(crate) fn alive(&self) -> bool {
        !matches!(self.session.snapshot(), Event::Closed)
    }
    pub(crate) async fn probe(&self) -> Result<(), BackendError> {
        // Capsule confirmation is required; H2 PING alone cannot verify a VPN session.
        let mut state = self.session.subscribe();
        tokio::time::timeout(foldfin::DEADLINE, async {
            loop {
                match state.borrow_and_update().clone() {
                    Event::Running => break Ok(()),
                    Event::Preparing | Event::Recovering => (),
                    other => break Err(error(format!("session ended: {other:?}"))),
                }
                state.changed().await.map_err(error)?;
            }
        })
        .await
        .map_err(timeout_error)??;
        // Revocation or carrier loss must preempt an in-flight datagram
        // probe. Otherwise a lost peer can keep the manager read lock until
        // the full retry deadline and delay the actor's recovery.
        let start = Instant::now();
        let result = tokio::select! {
            biased;
            _ = state.changed() => Err(Error::Closed),
            result = self.session.probe_carrier() => result,
        };
        if let Some(t) = &self.trace {
            t.record(
                "probe",
                result.as_ref().err().map_or("ok", diagnostics::reason),
                start.elapsed(),
                self.active,
            );
        }
        result.map_err(connection_error)?;
        *self.last_probe.lock().unwrap() = Some(Instant::now());
        Ok(())
    }
    pub(crate) async fn stop(mut self) -> Result<(), BackendError> {
        if let Some(t) = self.trace.take() {
            t.finish("stop");
        }
        self.session.stop().await.map_err(error)
    }
}

impl Drop for FoldfinTunnel {
    fn drop(&mut self) {
        if let Some(t) = self.trace.take() {
            t.finish("dropped");
        }
    }
}

// Initial conflicts remain terminal. An established static slot may outlive
// a lost carrier by 45 seconds. Never allow an unbounded 409 retry policy.
fn draining_slot(e: &Error, same_endpoint: bool, since: &mut Option<Instant>) -> bool {
    same_endpoint
        && matches!(e, Error::Rejected(409))
        && since.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(60)
}

fn loss_code(kind: Option<LossKind>) -> &'static str {
    use LossKind::*;
    match kind {
        Some(ControlClosed) => "control_stream_ended",
        Some(PeerCancelled) => "peer_cancelled",
        Some(DeviceClosed) => "packet_device_closed",
        Some(DatagramTimeout) => "datagram_timeout",
        Some(Timeout) => "timeout",
        Some(Reset) => "reset",
        Some(Closed) => "closed",
        Some(PathMtu) => "mtu",
        Some(Io) => "io",
        Some(Protocol) => "protocol",
        Some(Rejected) => "rejected",
        Some(Tls) => "tls",
        _ => "lost",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loss_does_not_require_parsing_the_error_message() {
        assert_eq!(
            loss_code(Some(LossKind::ControlClosed)),
            "control_stream_ended"
        );
        assert_eq!(loss_code(Some(LossKind::PeerCancelled)), "peer_cancelled");
        assert_eq!(
            loss_code(Some(LossKind::DeviceClosed)),
            "packet_device_closed"
        );
        assert_eq!(loss_code(None), "lost");
    }
    #[test]
    fn a_busy_slot_only_retries_within_a_limited_recovery_window() {
        let mut start = None;
        assert!(!draining_slot(&Error::Rejected(409), false, &mut start));
        assert!(!draining_slot(&Error::Rejected(403), true, &mut start));
        assert!(start.is_none());
        assert!(draining_slot(&Error::Rejected(409), true, &mut start));
        start = Some(Instant::now() - Duration::from_secs(61));
        assert!(!draining_slot(&Error::Rejected(409), true, &mut start));
    }
    #[test]
    fn identity_authorization_and_protocol_failures_are_terminal() {
        use foldfin::error::Error;
        for cause in [
            Error::Rejected(401),
            Error::Rejected(403),
            Error::Rejected(409),
            Error::InvalidConfig("invalid identity".into()),
            Error::Unsupported("invalid capsule negotiation"),
        ] {
            let failure = crate::actor::types::AttemptError::Backend {
                error: connection_error(cause),
            };
            assert!(failure.is_fatal_for_cycle());
            assert!(!failure.permits_endpoint_retry());
        }
        for cause in [
            Error::Timeout("handshake"),
            Error::Io(std::io::ErrorKind::ConnectionRefused.into()),
            Error::PathMtu {
                required: 1280,
                available: 1200,
            },
        ] {
            let failure = crate::actor::types::AttemptError::Backend {
                error: connection_error(cause),
            };
            assert!(!failure.is_fatal_for_cycle());
            assert!(failure.permits_endpoint_retry());
        }
    }
}
