//! Foldfin engine adapter. Host networking and reconnect policy stay in the actor.
use crate::{
    backend::BackendError,
    foldfin_config::{FoldfinVpnConfig, TransportPolicy},
};
use foldfin::{
    auto::{Auto, Protocol},
    client::Client,
    error::Error,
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
    config: FoldfinVpnConfig,
    active_endpoint: String,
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

async fn dial(
    protocol: Protocol,
    config: &FoldfinVpnConfig,
    endpoint: SocketAddr,
    underlay: &dyn crate::underlay::Underlay,
) -> foldfin::error::Result<Carrier> {
    let tuning = config.tuning().client();
    let client = config.client_config()?;
    match protocol {
        Protocol::H2 => {
            let socket = if endpoint.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            underlay.prepare_tcp(&socket).map_err(preparation)?;
            let tcp = socket.connect(endpoint).await?;
            Ok(Client::connect_over_with_config(client, tcp, tuning)
                .await?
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
            underlay.prepare_udp(&socket).map_err(preparation)?;
            if let Err(error) = foldfin::h3_transport::tune_udp_socket(&socket) {
                tracing::debug!(%error, "using OS UDP buffer limits");
            }
            Ok(foldfin::h3_client::Client::connect_over_with_config(
                client, socket, endpoint, tuning,
            )
            .await?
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
            config: config.clone(),
            active_endpoint: config.endpoint().to_owned(),
            underlay,
            selector: None,
            active: None,
            started: Instant::now(),
            last_probe: Mutex::new(None),
        };
        if let Err(cause) = tunnel.attach(config, endpoint).await {
            let _ = tunnel.session.stop().await;
            return Err(cause);
        }
        Ok(tunnel)
    }

    async fn attach(
        &mut self,
        config: &FoldfinVpnConfig,
        endpoint: SocketAddr,
    ) -> Result<(), BackendError> {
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
                    let carrier = dial(protocol, config, endpoint, underlay).await?;
                    session.recover(carrier).await?;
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
                            dial(Protocol::H3, config, endpoint, underlay),
                        )
                        .await
                        .unwrap_or(Err(Error::Timeout("QUIC handshake")));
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
                                    dial(kind, config, endpoint, underlay).await
                                }
                            }
                        })
                        .await
                }
            }
        })
        .await
        .map_err(timeout_error)?
        .map_err(connection_error)?;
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
        if matches!(self.session.snapshot(), Event::CarrierLost { .. })
            && let (Some((_, selector)), Some(kind)) = (&mut self.selector, self.active.take())
        {
            *self.last_probe.lock().unwrap() = None;
            selector
                .watch(&mut self.session, kind)
                .await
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
            let addresses = match self
                .underlay
                .clone()
                .resolve(host.clone(), identity.clone())
                .await
            {
                Ok(addresses) => addresses,
                Err(cause) if cause.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(socket_error(cause));
                }
                Err(cause) => {
                    last = BackendError::EndpointUnavailable {
                        detail: format!("Foldfin endpoint DNS: {cause}"),
                    };
                    continue;
                }
            };
            for ip in addresses {
                let endpoint = SocketAddr::new(ip, port);
                let result = match self.attach(&config, endpoint).await {
                    Ok(()) => self.probe().await,
                    Err(cause) => Err(cause),
                };
                match result {
                    Ok(()) => {
                        self.active_endpoint = config.endpoint().to_owned();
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

    pub(crate) fn carrier_health(&self) -> crate::actor::types::CarrierHealth {
        use crate::actor::types::CarrierHealth;
        match self.session.snapshot() {
            Event::Running => CarrierHealth::Ready,
            Event::Preparing | Event::Recovering => CarrierHealth::Preparing,
            Event::CarrierLost { .. } | Event::Closed => CarrierHealth::Lost,
        }
    }

    pub(crate) async fn invalidate_carrier(&mut self) {
        self.selector = None;
        self.active = None;
        self.session.underlay_changed().await;
        *self.last_probe.lock().unwrap() = None;
    }

    pub(crate) fn stats(&self) -> foldfin::stats::TrafficStats {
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
        tokio::select! {
            biased;
            _ = state.changed() => return Err(error("session changed during probe")),
            result = self.session.probe_carrier() => result.map_err(connection_error)?,
        }
        *self.last_probe.lock().unwrap() = Some(Instant::now());
        Ok(())
    }
    pub(crate) async fn stop(mut self) -> Result<(), BackendError> {
        self.session.stop().await.map_err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
