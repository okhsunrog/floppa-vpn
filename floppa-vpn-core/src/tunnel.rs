//! GotatunTunnel - WireGuard tunnel using gotatun library

use super::backend::BackendError;
#[cfg(not(target_os = "android"))]
use super::platform::TunParams;
use super::protocol::Protocol;
use crate::actor::types::{FoldfinCarrier, RawStats};
use floppa_tunnel_config::{TunnelConfig, device};
use gotatun::device::{Device, DeviceBuilder};
use gotatun::tun::tun_async_device::TunDevice;
use gotatun::udp::socket::UdpSocketFactory;
#[cfg(not(target_os = "android"))]
use shoes_lite::tun::TunServerConfig;
#[cfg(not(target_os = "android"))]
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
#[allow(unused_imports)]
use tracing::{error, info, warn};

/// Fixed Wintun adapter GUID for WireGuard tunnels.
/// Different from VLESS to avoid adapter conflicts, but fixed to prevent
/// Windows "new network detected" popups on every connect.
#[cfg(target_os = "windows")]
const WG_DEVICE_GUID: u128 = 0xF109_9A00_C1EE_40A0_B5EC_DE3A_F109_9A00;

/// Fixed Wintun adapter GUID for VLESS tunnels.
#[cfg(target_os = "windows")]
const VLESS_DEVICE_GUID: u128 = 0xF109_9A00_C1EE_40A0_B5EC_DE3A_F109_9A01;

#[cfg(target_os = "android")]
use std::os::fd::RawFd;

#[cfg(target_os = "android")]
use gotatun::udp::{UdpTransportFactory, UdpTransportFactoryParams};

/// Type alias for our device configuration (desktop)
#[cfg(not(target_os = "android"))]
type FloppaDevice = Device<(UdpSocketFactory, TunDevice, TunDevice)>;

/// Type alias for our device configuration (Android with socket protection)
#[cfg(target_os = "android")]
type FloppaDevice = Device<(AndroidUdpSocketFactory, TunDevice, TunDevice)>;

/// Global socket protection callback for Android
/// This is set by the Tauri plugin and called when sockets need to be protected
#[cfg(target_os = "android")]
static SOCKET_PROTECT_CALLBACK: std::sync::OnceLock<Box<dyn Fn(RawFd) -> bool + Send + Sync>> =
    std::sync::OnceLock::new();

/// Set the socket protection callback (called from Tauri plugin initialization)
#[cfg(target_os = "android")]
pub fn set_socket_protect_callback<F>(callback: F)
where
    F: Fn(RawFd) -> bool + Send + Sync + 'static,
{
    let _ = SOCKET_PROTECT_CALLBACK.set(Box::new(callback));
}

/// Android UDP socket factory that protects sockets from VPN routing
#[cfg(target_os = "android")]
pub struct AndroidUdpSocketFactory;

/// Binds through the standard factory, then hands the descriptor to `VpnService.protect()` so the
/// tunnel's own UDP traffic bypasses the tunnel.
///
/// gotatun 0.9 replaced the separate IPv4 and IPv6 sockets with one dual-stack socket, which is
/// why there is a single descriptor to protect here rather than two. That removes a state this
/// used to be able to reach: one family protected and the other not, which would have routed half
/// the handshake traffic back into the tunnel it was trying to establish.
#[cfg(target_os = "android")]
impl UdpTransportFactory for AndroidUdpSocketFactory {
    type Send = <UdpSocketFactory as UdpTransportFactory>::Send;
    type Recv = <UdpSocketFactory as UdpTransportFactory>::Recv;

    async fn bind(
        &mut self,
        params: &UdpTransportFactoryParams,
    ) -> std::io::Result<(Self::Send, Self::Recv)> {
        // UdpSocketFactory carries buffer-size fields, so it is constructed via ::default()
        // rather than as a unit struct.
        let (udp_tx, udp_rx) = UdpSocketFactory::default().bind(params).await?;

        if let Some(callback) = SOCKET_PROTECT_CALLBACK.get() {
            use std::os::fd::AsFd;
            use std::os::fd::AsRawFd;

            if !callback(udp_tx.as_fd().as_raw_fd()) {
                warn!("Failed to protect the UDP socket");
            }
        } else {
            error!("Socket protect callback not set! VPN may not work correctly.");
        }

        Ok((udp_tx, udp_rx))
    }
}

/// Classify a failure of the engine or its device.
///
/// Walks the error's source chain for an `io::Error`, so a refused privilege — the socket mark
/// without `CAP_NET_ADMIN` — is recognised by its kind. It used to be recognised by the text
/// "Operation not permitted", which a `setlocale` from the GTK side turns into something else.
fn engine_error(what: &str, e: impl std::error::Error + 'static) -> BackendError {
    let detail = format!("{what}: {e}");
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&e);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && io.kind() == std::io::ErrorKind::PermissionDenied
        {
            return BackendError::PermissionDenied { detail };
        }
        source = err.source();
    }
    BackendError::Engine { detail }
}

fn invalid_config(detail: impl std::fmt::Display) -> BackendError {
    BackendError::InvalidConfig {
        detail: detail.to_string(),
    }
}

/// GotatunTunnel manages a WireGuard / AmneziaWG tunnel using gotatun
pub struct GotatunTunnel {
    device: Option<FloppaDevice>,
    interface_name: String,
    connected_at: Option<std::time::Instant>,
}

impl GotatunTunnel {
    /// Resolve the endpoint hostname to a `SocketAddr`.
    #[cfg(target_os = "android")]
    async fn resolve_endpoint(config: &TunnelConfig) -> Result<std::net::SocketAddr, BackendError> {
        let endpoint = &config.peer.endpoint;
        let (host, port) = floppa_net::split_endpoint(&endpoint.to_string())
            .map_err(|detail| BackendError::Engine { detail })?;
        let addresses =
            floppa_net::resolver()
                .resolve(&host)
                .await
                .map_err(|e| BackendError::Engine {
                    detail: format!("Failed to resolve endpoint '{endpoint}': {e}"),
                })?;
        Ok(std::net::SocketAddr::new(addresses[0], port))
    }

    /// Create a new tunnel from a WireGuard or AmneziaWG config (desktop platforms).
    ///
    /// `endpoint` is the pre-resolved server address so the hostname is only resolved once, by the
    /// attempt that is bringing the tunnel up. `tun_params` carries platform-specific
    /// configuration from the platform layer.
    #[cfg(not(target_os = "android"))]
    #[allow(unused_variables, unused_mut)]
    pub async fn new(
        config: &TunnelConfig,
        interface_name: &str,
        tun_params: &TunParams,
        endpoint: std::net::SocketAddr,
    ) -> Result<Self, BackendError> {
        info!("Creating gotatun tunnel on interface {}", interface_name);

        // Create TUN device configuration.
        //
        // The MTU has to be set here, on the device itself: the config's value is what the peer
        // sized the tunnel for, and it is what the local TCP stack derives its MSS from. Leaving
        // the `tun` crate's 1500 default in place makes the stack advertise an MSS of 1460, so the
        // far end sends full-size segments that only fit inside the tunnel once encapsulated on a
        // 1500-byte path — anything shorter (PPPoE, LTE, another tunnel underneath) black-holes
        // them, and AmneziaWG's obfuscation makes the overhead larger still.
        let mut tun_config = tun::Configuration::default();
        tun_config.tun_name(interface_name);
        tun_config.mtu(config.mtu());

        #[cfg(target_os = "windows")]
        {
            tun_config.metric(1);
            let wintun_file = tun_params.wintun_file.clone();
            tun_config.platform_config(|cfg| {
                cfg.device_guid(WG_DEVICE_GUID);
                if let Some(ref path) = wintun_file {
                    cfg.wintun_file(path);
                }
            });
        }

        #[cfg(target_os = "macos")]
        tun_config.platform_config(|p| {
            p.enable_routing(false);
        });

        // Create the TUN device
        let tun_device = tun::create_as_async(&tun_config)
            .map_err(|e| engine_error("creating the TUN device", e))?;

        // Wrap in gotatun's TunDevice
        let gota_tun = TunDevice::from_tun_device(tun_device)
            .map_err(|e| engine_error("wrapping the TUN device", e))?;

        // Build the device with all configuration
        let mut builder = DeviceBuilder::new()
            .with_udp(UdpSocketFactory::default())
            .with_ip(gota_tun);

        #[cfg(target_os = "linux")]
        {
            builder = builder.with_fwmark(crate::socket_mark::FWMARK);
        }

        // Key, peer, and AmneziaWG obfuscation when the config carries it.
        let builder = device::configure(builder, config, endpoint).map_err(invalid_config)?;

        let device = builder
            .build()
            .await
            .map_err(|e| engine_error("building the tunnel device", e))?;

        info!("Tunnel configured successfully");

        Ok(Self {
            device: Some(device),
            interface_name: interface_name.to_string(),
            connected_at: Some(std::time::Instant::now()),
        })
    }

    /// Create a new tunnel from a raw file descriptor (Android)
    ///
    /// On Android, the VpnService creates the TUN interface and provides us
    /// with the file descriptor. We just wrap it and use it with gotatun.
    #[cfg(target_os = "android")]
    pub async fn from_fd(config: &TunnelConfig, tun_fd: RawFd) -> Result<Self, BackendError> {
        use tun::AbstractDevice;

        info!("Creating gotatun tunnel from fd {}", tun_fd);

        let endpoint = Self::resolve_endpoint(config).await?;

        // Create TUN device from raw fd
        let mut tun_config = tun::Configuration::default();
        tun_config.raw_fd(tun_fd);
        tun_config.close_fd_on_drop(false); // VpnService owns the fd
        tun_config.up();

        // Create the TUN device from existing fd
        let mut tun_device = tun::create_as_async(&tun_config)
            .map_err(|e| engine_error("creating the TUN device from the descriptor", e))?;

        // HACK: the `tun` crate stubs out MTU on Android (it just stores the value).
        // gotatun reads MTU from this, so we need to set it here with the correct value.
        let mtu = config.mtu();
        tun_device
            .set_mtu(mtu)
            .map_err(|e| engine_error("setting the TUN MTU", e))?;
        info!("Set TUN MTU to {}", mtu);

        // Wrap in gotatun's TunDevice
        let gota_tun = TunDevice::from_tun_device(tun_device)
            .map_err(|e| engine_error("wrapping the TUN device", e))?;

        // Build the device with the Android socket factory, then the key, peer, and AmneziaWG
        // obfuscation when the config carries it.
        let builder = DeviceBuilder::new()
            .with_udp(AndroidUdpSocketFactory)
            .with_ip(gota_tun);
        let builder = device::configure(builder, config, endpoint).map_err(invalid_config)?;

        let device = builder
            .build()
            .await
            .map_err(|e| engine_error("building the tunnel device", e))?;

        info!("Tunnel configured successfully");

        Ok(Self {
            device: Some(device),
            interface_name: format!("tun_fd_{}", tun_fd),
            connected_at: Some(std::time::Instant::now()),
        })
    }

    /// Get traffic statistics
    pub async fn get_stats(&self) -> Result<RawStats, String> {
        let device = self.device.as_ref().ok_or("Device not initialized")?;
        let peers = device.peers().await;

        let mut stats = RawStats::default();
        for peer_stats in peers {
            if let Some(age) = peer_stats.stats.last_handshake {
                stats.handshake_age = Some(
                    stats
                        .handshake_age
                        .map_or(age, |previous| previous.min(age)),
                );
            }
            stats.rx_bytes += peer_stats.stats.rx_bytes as u64;
            stats.tx_bytes += peer_stats.stats.tx_bytes as u64;
        }
        Ok(stats)
    }

    /// Get time since last packet was received (seconds ago)
    pub async fn get_last_packet_received(&self) -> Option<i64> {
        let device = self.device.as_ref()?;
        let peers = device.peers().await;

        for peer_stats in peers {
            if let Some(duration) = peer_stats.stats.last_packet_received {
                return Some(duration.as_secs() as i64);
            }
        }
        None
    }

    /// How long the far side has been silent.
    ///
    /// The discriminating signal here is the **handshake**, not the last inbound packet: an idle
    /// but perfectly healthy tunnel receives nothing for minutes at a time, while
    /// `PersistentKeepalive` keeps it *sending*, and a send past `REKEY_AFTER_TIME` starts a new
    /// handshake. So a healthy peer rekeys about every two minutes whether or not anyone is using
    /// the link, and a handshake older than one rekey cycle means the far side stopped answering.
    ///
    /// A peer with no session at all — `time_since_last_handshake` is `None` once the last one
    /// expires — has been silent for as long as the tunnel has existed, which is why uptime is the
    /// fallback rather than "unknown": that state is exactly what a peer deleted on the server
    /// looks like a few minutes later.
    ///
    /// Inbound packets count as evidence too, and the most recent of the two wins: this must never
    /// call a tunnel that is visibly carrying traffic silent.
    pub async fn silence(&self) -> Option<Duration> {
        let device = self.device.as_ref()?;
        let uptime = self.connection_duration().unwrap_or_default();

        let mut quietest: Option<Duration> = None;
        for peer_stats in device.peers().await {
            let evidence = [
                peer_stats.stats.last_handshake,
                peer_stats.stats.last_packet_received,
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap_or(uptime);
            quietest = Some(quietest.map_or(evidence, |q: Duration| q.min(evidence)));
        }
        // Capped by uptime: a peer's timers are its own, and a tunnel cannot have been silent for
        // longer than it has existed.
        Some(quietest.unwrap_or(uptime).min(uptime))
    }

    /// Rebind the tunnel's socket and force a fresh handshake, keeping the TUN.
    ///
    /// The whole tunnel does not need rebuilding when the phone changes network or the peer stops
    /// answering: the descriptor, the routes and the split rules are all still right, and only the
    /// UDP socket underneath is wrong. `suspend`/`resume` drops the connection tasks, binds a new
    /// socket *through our factory* — which is what re-runs `VpnService.protect()` on Android —
    /// and clears the sessions, so the next packet starts a handshake instead of using a key the
    /// far side may have forgotten.
    pub async fn rebind(&self) -> Result<(), BackendError> {
        let device = self.device.as_ref().ok_or(BackendError::NotRunning)?;
        device.suspend().await;
        device
            .resume()
            .await
            .map_err(|e| engine_error("rebinding the tunnel socket", e))
    }

    /// Get connection duration
    pub fn connection_duration(&self) -> Option<Duration> {
        self.connected_at.map(|t| t.elapsed())
    }

    /// Get interface name
    pub fn interface_name(&self) -> &str {
        &self.interface_name
    }

    /// Stop the tunnel
    pub async fn stop(mut self) -> Result<(), BackendError> {
        info!("Stopping gotatun tunnel");
        if let Some(device) = self.device.take() {
            device.stop().await;
            info!("Gotatun tunnel stopped");
        }
        Ok(())
    }
}

impl Drop for GotatunTunnel {
    fn drop(&mut self) {
        if self.device.is_some() {
            error!("GotatunTunnel dropped without calling stop()");
        }
    }
}

/// What a VLESS tunnel's interface needs kept alive beside the tunnel.
///
/// On macOS shoes-lite ignores the interface name it is given and takes whatever `utun` the system
/// hands out, so the interface is opened here and lent to it as a descriptor. The interface lives
/// exactly as long as this does.
#[cfg(target_os = "macos")]
type VlessLink = std::os::fd::OwnedFd;
#[cfg(not(target_os = "macos"))]
type VlessLink = ();

/// Open the `utun` interface called `name`. Closing the descriptor removes it.
#[cfg(target_os = "macos")]
fn open_utun(name: &str, mtu: Option<u16>) -> Result<VlessLink, BackendError> {
    use std::os::fd::{FromRawFd, IntoRawFd};

    let mut config = tun::Configuration::default();
    config.tun_name(name);
    if let Some(mtu) = mtu {
        config.mtu(mtu);
    }
    let device = tun::create(&config).map_err(|e| engine_error("creating the TUN device", e))?;
    // SAFETY: `into_raw_fd` gives up the device's only descriptor, so this owns it alone.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(device.into_raw_fd()) })
}

/// Active tunnel — wraps either a WireGuard (gotatun) or VLESS tunnel.
enum ActiveTunnel {
    WireGuard(GotatunTunnel),
    Vless(shoes_lite::api::VlessTunnel, VlessLink),
    Foldfin(Box<crate::foldfin_tunnel::FoldfinTunnel>),
}

impl ActiveTunnel {
    async fn get_stats(&self) -> Option<RawStats> {
        match self {
            Self::WireGuard(t) => t.get_stats().await.ok(),
            Self::Foldfin(t) => {
                let stats = t.stats();
                Some(RawStats {
                    handshake_age: None,
                    foldfin_carrier: t.transport().map(|carrier| match carrier {
                        foldfin::auto::Protocol::H2 => FoldfinCarrier::H2,
                        foldfin::auto::Protocol::H3 => FoldfinCarrier::H3,
                    }),
                    tx_bytes: stats.tx_bytes,
                    rx_bytes: stats.rx_bytes,
                })
            }
            Self::Vless(t, _) => {
                let stats = t.get_stats();
                Some(RawStats {
                    handshake_age: None,
                    foldfin_carrier: None,
                    tx_bytes: stats.tx_bytes,
                    rx_bytes: stats.rx_bytes,
                })
            }
        }
    }

    async fn get_last_packet_received(&self) -> Option<i64> {
        match self {
            Self::WireGuard(t) => t.get_last_packet_received().await,
            Self::Foldfin(t) => t.last_rx().map(|d| d.as_secs() as i64),
            Self::Vless(t, _) => t
                .time_since_last_packet_received()
                .map(|d| d.as_secs() as i64),
        }
    }

    fn connection_duration(&self) -> Option<Duration> {
        match self {
            Self::WireGuard(t) => t.connection_duration(),
            Self::Foldfin(t) => Some(t.duration()),
            Self::Vless(t, _) => Some(t.connection_duration()),
        }
    }

    /// How long the far side has been silent — see [`GotatunTunnel::silence`].
    ///
    /// VLESS has no handshake to age, so its evidence is inbound traffic; a successful
    /// [`Self::probe`] counts as inbound traffic, which is what keeps an idle proxy from looking
    /// dead.
    async fn silence(&self) -> Option<Duration> {
        match self {
            Self::WireGuard(t) => t.silence().await,
            Self::Foldfin(t) => Some(t.silence()),
            Self::Vless(t, _) => Some(
                t.time_since_last_packet_received()
                    .unwrap_or_else(|| t.connection_duration())
                    .min(t.connection_duration()),
            ),
        }
    }

    /// Make the far side prove it is there, and return whether it did.
    ///
    /// Not the same question as [`Self::silence`], which only reads what has already happened.
    /// This one costs a round trip, and it is the only thing entitled to turn silence into a
    /// verdict: a tunnel with no keepalive, or one whose phone has been asleep, is silent without
    /// being dead, and tearing such a tunnel down on age alone is how a healthy one gets killed on
    /// wake.
    async fn probe(&self) -> Result<(), BackendError> {
        match self {
            // A fresh handshake *is* the proof, and the rebind is what makes it happen now rather
            // than at the next rekey.
            Self::WireGuard(t) => t.rebind().await,
            Self::Foldfin(t) => t.probe().await,
            Self::Vless(t, _) => t
                .ping(Duration::from_secs(10))
                .await
                .map_err(|detail| BackendError::Engine { detail }),
        }
    }

    /// Recover from the ground moving: the phone changed network.
    ///
    /// WireGuard's socket is bound to a network that is now gone and every packet it sends falls
    /// into a hole, so it is rebound. VLESS dials a TCP connection per flow and protects each one
    /// as it is dialled, so it heals on its own — the connections open across the old network die
    /// with it, and nothing here can save them.
    async fn network_changed(&mut self) -> Result<(), BackendError> {
        match self {
            Self::WireGuard(t) => t.rebind().await,
            Self::Foldfin(t) => t.network_changed().await,
            Self::Vless(..) => Ok(()),
        }
    }

    async fn ping(&self) -> Result<(), BackendError> {
        match self {
            Self::Vless(t, _) => t
                .ping(Duration::from_secs(10))
                .await
                .map_err(|detail| BackendError::Engine { detail }),
            Self::Foldfin(t) => t.probe().await,
            Self::WireGuard(_) => Ok(()), // WireGuard has handshake-based health
        }
    }

    async fn stop(self) -> Result<(), BackendError> {
        match self {
            Self::WireGuard(t) => t.stop().await,
            Self::Foldfin(t) => t.stop().await,
            // `_link` is dropped at the end of this arm, when nothing reads from it any more. On
            // macOS that is what removes the interface.
            Self::Vless(t, _link) => t
                .stop()
                .await
                .map_err(|detail| BackendError::Engine { detail }),
        }
    }
}

/// What is running, reported by the process that owns it.
///
/// Recorded at start rather than inferred later: the protocol used to be guessed from whichever
/// config the settings happened to name, so an adopted tunnel could confidently report the wrong
/// one after a failed probe cycle had rewritten that setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelMeta {
    pub protocol: Protocol,
    pub endpoint: String,
    pub address: String,
}

/// Tunnel manager that owns the tunnel and provides thread-safe access
pub struct TunnelManager {
    tunnel: RwLock<Option<(ActiveTunnel, TunnelMeta)>>,
}

impl TunnelManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Stop existing tunnel if any (helper for start methods).
    async fn stop_existing(
        tunnel_guard: &mut Option<(ActiveTunnel, TunnelMeta)>,
    ) -> Result<(), BackendError> {
        if let Some((tunnel, _)) = tunnel_guard.take() {
            tunnel.stop().await?;
        }
        Ok(())
    }

    /// Identity of the running tunnel, if there is one.
    pub async fn meta(&self) -> Option<TunnelMeta> {
        self.tunnel
            .read()
            .await
            .as_ref()
            .filter(|(t, _)| !matches!(t, ActiveTunnel::Foldfin(f) if !f.alive()))
            .map(|(t, m)| {
                let mut meta = m.clone();
                if let ActiveTunnel::Foldfin(f) = t {
                    meta.endpoint = f.endpoint().to_string();
                }
                meta
            })
    }

    /// Start a WireGuard / AmneziaWG tunnel on desktop platforms (creates TUN device)
    #[cfg(not(target_os = "android"))]
    pub async fn start_wireguard(
        &self,
        config: &TunnelConfig,
        interface_name: &str,
        tun_params: &TunParams,
        endpoint: std::net::SocketAddr,
    ) -> Result<(), BackendError> {
        let mut tunnel_guard = self.tunnel.write().await;
        Self::stop_existing(&mut tunnel_guard).await?;

        let tunnel = GotatunTunnel::new(config, interface_name, tun_params, endpoint).await?;
        *tunnel_guard = Some((
            ActiveTunnel::WireGuard(tunnel),
            TunnelMeta {
                protocol: wireguard_family(config),
                endpoint: endpoint.to_string(),
                address: config.interface.address.to_string(),
            },
        ));

        Ok(())
    }

    /// Start a WireGuard / AmneziaWG tunnel using a raw file descriptor (Android only)
    #[cfg(target_os = "android")]
    pub async fn start_wireguard_with_fd(
        &self,
        config: &TunnelConfig,
        tun_fd: RawFd,
    ) -> Result<(), BackendError> {
        let mut tunnel_guard = self.tunnel.write().await;
        Self::stop_existing(&mut tunnel_guard).await?;

        let tunnel = GotatunTunnel::from_fd(config, tun_fd).await?;
        *tunnel_guard = Some((
            ActiveTunnel::WireGuard(tunnel),
            TunnelMeta {
                protocol: wireguard_family(config),
                endpoint: config.peer.endpoint.to_string(),
                address: config.interface.address.to_string(),
            },
        ));

        Ok(())
    }

    /// Start VLESS tunnel on desktop platforms
    #[cfg(not(target_os = "android"))]
    #[allow(unused_variables)]
    pub async fn start_vless(
        &self,
        config: &shoes_lite::api::VlessConfig,
        interface_name: &str,
        tun_params: &TunParams,
    ) -> Result<(), BackendError> {
        #[cfg(target_os = "linux")]
        {
            crate::socket_mark::preflight().map_err(|e| BackendError::PermissionDenied {
                detail: e.to_string(),
            })?;
        }
        let mut tunnel_guard = self.tunnel.write().await;
        Self::stop_existing(&mut tunnel_guard).await?;

        let mut tun_config = TunServerConfig::new()
            .tun_name(interface_name.to_string())
            .manage_device(tun_params.manage_device);

        #[cfg(target_os = "windows")]
        {
            tun_config = tun_config.device_guid(VLESS_DEVICE_GUID);
            if let Some(ref path) = tun_params.wintun_file {
                tun_config = tun_config.wintun_file(path);
            }
        }

        if let Some(ref addr_str) = config.address {
            let addr: IpAddr = addr_str
                .parse()
                .map_err(|e| invalid_config(format!("tunnel address '{addr_str}': {e}")))?;
            tun_config = tun_config.address(addr);
        }
        if let Some(mtu) = config.mtu {
            tun_config = tun_config.mtu(mtu);
        }

        #[cfg(target_os = "macos")]
        let link = {
            use std::os::fd::AsRawFd;
            let link = open_utun(interface_name, config.mtu)?;
            tun_config = tun_config.raw_fd(link.as_raw_fd()).close_fd_on_drop(false);
            link
        };
        #[cfg(not(target_os = "macos"))]
        let link = ();

        let tunnel = shoes_lite::api::VlessTunnel::start(config, tun_config)
            .await
            .map_err(|detail| BackendError::Engine { detail })?;
        *tunnel_guard = Some((ActiveTunnel::Vless(tunnel, link), vless_meta(config)));
        Ok(())
    }

    /// Start VLESS tunnel using a raw file descriptor (Android)
    #[cfg(target_os = "android")]
    pub async fn start_vless_with_fd(
        &self,
        config: &shoes_lite::api::VlessConfig,
        tun_fd: i32,
    ) -> Result<(), BackendError> {
        info!(
            "Starting VLESS tunnel from fd={}, server={}, sni={}, mtu={:?}",
            tun_fd, config.server_addr, config.server_name, config.mtu
        );
        let mut tunnel_guard = self.tunnel.write().await;
        Self::stop_existing(&mut tunnel_guard).await?;

        let tunnel = shoes_lite::api::VlessTunnel::from_fd(config, tun_fd)
            .await
            .map_err(|detail| BackendError::Engine { detail })?;
        info!("VLESS tunnel started successfully from fd={}", tun_fd);
        *tunnel_guard = Some((ActiveTunnel::Vless(tunnel, ()), vless_meta(config)));
        Ok(())
    }

    /// Start Foldfin with caller-owned packet endpoints (also used by integration tests).
    pub async fn start_foldfin_packets(
        &self,
        config: &crate::foldfin_config::FoldfinVpnConfig,
        endpoint: std::net::SocketAddr,
        device: foldfin::packet::PacketDevice,
    ) -> Result<(), BackendError> {
        self.start_foldfin_packets_on(
            config,
            endpoint,
            device,
            Arc::new(crate::underlay::NativeUnderlay),
        )
        .await
    }

    /// Attach a host-owned underlay to this session. Retained across carrier recovery.
    pub async fn start_foldfin_packets_on(
        &self,
        config: &crate::foldfin_config::FoldfinVpnConfig,
        endpoint: std::net::SocketAddr,
        device: foldfin::packet::PacketDevice,
        underlay: Arc<dyn crate::underlay::Underlay>,
    ) -> Result<(), BackendError> {
        let mut guard = self.tunnel.write().await;
        Self::stop_existing(&mut guard).await?;
        let tunnel =
            crate::foldfin_tunnel::FoldfinTunnel::start(config, endpoint, device, underlay).await?;
        *guard = Some((
            ActiveTunnel::Foldfin(Box::new(tunnel)),
            TunnelMeta {
                protocol: Protocol::Foldfin,
                endpoint: config.endpoint().to_owned(),
                address: config.address().to_string(),
            },
        ));
        Ok(())
    }

    #[cfg(not(target_os = "android"))]
    pub async fn start_foldfin(
        &self,
        config: &crate::foldfin_config::FoldfinVpnConfig,
        interface_name: &str,
        tun_params: &TunParams,
        endpoint: std::net::SocketAddr,
    ) -> Result<(), BackendError> {
        #[cfg(target_os = "linux")]
        {
            let _ = tun_params;
            crate::socket_mark::preflight().map_err(|e| BackendError::PermissionDenied {
                detail: e.to_string(),
            })?;
            let device = foldfin::adapters::tun::Tun::open(interface_name)
                .map_err(|e| engine_error("Foldfin TUN", e))?
                .into_device();
            self.start_foldfin_packets(config, endpoint, device).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, interface_name, tun_params, endpoint);
            Err(BackendError::Unsupported)
        }
    }

    #[cfg(target_os = "android")]
    pub async fn start_foldfin_with_fd(
        &self,
        config: &crate::foldfin_config::FoldfinVpnConfig,
        tun_fd: RawFd,
        endpoint: std::net::SocketAddr,
        underlay: Arc<dyn crate::underlay::Underlay>,
    ) -> Result<(), BackendError> {
        use std::os::fd::{AsFd, BorrowedFd};
        // Kotlin retains its ParcelFileDescriptor. Only our CLOEXEC duplicate is consumed.
        // SAFETY: the service keeps its descriptor open throughout this call.
        let borrowed = unsafe { BorrowedFd::borrow_raw(tun_fd) };
        let owned = borrowed
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| engine_error("duplicate Foldfin TUN", e))?;
        let device = foldfin::adapters::tun::Tun::from_owned_fd(owned)
            .map_err(|e| engine_error("Foldfin TUN", e))?
            .into_device();
        self.start_foldfin_packets_on(config, endpoint, device, underlay)
            .await
    }

    pub async fn stop(&self) -> Result<(), BackendError> {
        let mut tunnel_guard = self.tunnel.write().await;
        if let Some((tunnel, _)) = tunnel_guard.take() {
            tunnel.stop().await?;
        }
        Ok(())
    }

    pub async fn get_stats(&self) -> Option<RawStats> {
        let tunnel_guard = self.tunnel.read().await;
        if let Some((tunnel, _)) = tunnel_guard.as_ref() {
            tunnel.get_stats().await
        } else {
            None
        }
    }

    pub async fn get_last_packet_received(&self) -> Option<i64> {
        let tunnel_guard = self.tunnel.read().await;
        if let Some((tunnel, _)) = tunnel_guard.as_ref() {
            tunnel.get_last_packet_received().await
        } else {
            None
        }
    }

    pub async fn get_connection_duration(&self) -> Option<Duration> {
        let tunnel_guard = self.tunnel.read().await;
        tunnel_guard
            .as_ref()
            .and_then(|(t, _)| t.connection_duration())
    }

    pub async fn ping(&self) -> Result<(), BackendError> {
        let tunnel_guard = self.tunnel.read().await;
        match tunnel_guard.as_ref() {
            Some((tunnel, _)) => tunnel.ping().await,
            None => Err(BackendError::NotRunning),
        }
    }

    /// How long the far side has been silent, if there is a tunnel to ask about.
    pub async fn silence(&self) -> Option<Duration> {
        let tunnel_guard = self.tunnel.read().await;
        match tunnel_guard.as_ref() {
            Some((tunnel, _)) => tunnel.silence().await,
            None => None,
        }
    }

    /// Ask the far side to prove it is there — see [`ActiveTunnel::probe`].
    pub async fn probe(&self) -> Result<(), BackendError> {
        let tunnel_guard = self.tunnel.read().await;
        match tunnel_guard.as_ref() {
            Some((tunnel, _)) => tunnel.probe().await,
            None => Err(BackendError::NotRunning),
        }
    }

    pub async fn carrier_health(&self) -> Option<crate::actor::types::CarrierHealth> {
        match self.tunnel.read().await.as_ref() {
            Some((ActiveTunnel::Foldfin(tunnel), _)) => Some(tunnel.carrier_health()),
            _ => None,
        }
    }

    /// One host-requested attempt, retaining the packet device. Cancellation leaves
    /// the candidate owned by the session for the next recovery or stop to clean up.
    pub async fn recover_carrier(&self) -> Result<(), BackendError> {
        match self.tunnel.write().await.as_mut() {
            Some((ActiveTunnel::Foldfin(tunnel), _)) => tunnel.recover().await,
            _ => Err(BackendError::Unsupported),
        }
    }

    /// Android invalidates its bound Foldfin carrier; the actor owns redial/retries.
    pub async fn notify_network_changed_for(&self, generation: u64) -> Result<(), BackendError> {
        let mut guard = self.tunnel.write().await;
        match guard.as_mut() {
            Some((ActiveTunnel::Foldfin(tunnel), _)) => {
                if tunnel.service_generation() == Some(generation) {
                    tunnel.invalidate_carrier().await;
                }
                Ok(())
            }
            Some((tunnel, _)) => tunnel.network_changed().await,
            None => Ok(()),
        }
    }

    /// The phone changed network — see [`ActiveTunnel::network_changed`].
    ///
    /// Silently fine when nothing is running: this arrives from the OS, not from a caller who
    /// knows what state we are in.
    pub async fn network_changed(&self) -> Result<(), BackendError> {
        self.network_changed_in(None).await
    }

    /// Reject a queued notification for a superseded Foldfin service while
    /// holding the same lock that protects tunnel replacement.
    pub async fn network_changed_for(&self, generation: u64) -> Result<(), BackendError> {
        self.network_changed_in(Some(generation)).await
    }

    async fn network_changed_in(&self, generation: Option<u64>) -> Result<(), BackendError> {
        let mut tunnel_guard = self.tunnel.write().await;
        if let (Some(wanted), Some((ActiveTunnel::Foldfin(tunnel), _))) =
            (generation, tunnel_guard.as_ref())
            && tunnel.service_generation() != Some(wanted)
        {
            return Ok(());
        }
        match tunnel_guard.as_mut() {
            Some((tunnel, _)) => tunnel.network_changed().await,
            None => Ok(()),
        }
    }
}

impl Default for TunnelManager {
    fn default() -> Self {
        Self {
            tunnel: RwLock::new(None),
        }
    }
}

/// Which of the two gotatun-backed protocols a config is.
fn wireguard_family(config: &TunnelConfig) -> Protocol {
    if config.is_amneziawg() {
        Protocol::AmneziaWg
    } else {
        Protocol::WireGuard
    }
}

fn vless_meta(config: &shoes_lite::api::VlessConfig) -> TunnelMeta {
    TunnelMeta {
        protocol: Protocol::Vless,
        endpoint: config.server_addr.to_string(),
        address: config.address.clone().unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A wrapper shaped like the engine's own errors: the `io::Error` sits one or two sources
    /// deep, never at the top.
    #[derive(Debug, thiserror::Error)]
    enum Wrapped {
        #[error("bind failed")]
        Bind(#[source] std::io::Error),
        #[error("outer")]
        Outer(#[source] Box<Wrapped>),
    }

    #[test]
    fn a_refused_privilege_is_recognised_by_kind_wherever_it_sits_in_the_chain() {
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(
            engine_error("x", Wrapped::Bind(denied())),
            BackendError::PermissionDenied { .. }
        ));
        assert!(matches!(
            engine_error("x", Wrapped::Outer(Box::new(Wrapped::Bind(denied())))),
            BackendError::PermissionDenied { .. }
        ));
    }

    #[test]
    fn any_other_failure_is_an_engine_error_with_the_full_message() {
        let e = engine_error(
            "building",
            Wrapped::Bind(std::io::Error::from(std::io::ErrorKind::AddrInUse)),
        );
        assert_eq!(
            e,
            BackendError::Engine {
                detail: "building: bind failed".into()
            }
        );
    }
}
