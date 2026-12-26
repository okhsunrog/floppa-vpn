//! macOS platform implementation for VPN operations.
//!
//! - `utun` is created by the engine itself and dies with its descriptor, taking its addresses and
//!   routes along. There is no persistent device to prepare, so unlike Linux there is no helper:
//!   the process that owns the tunnel is root.
//! - Routes go through a routing socket ([`route`]). There is no socket mark either, so the
//!   endpoint is pinned to the underlying network by a host route, as on Windows.
//! - DNS is an entry of our own in the system configuration store, ahead of the default resolver.
//!   Nobody else's settings are rewritten, so there is nothing to put back but our own key.

pub(crate) mod route;
#[cfg(test)]
mod tests;

use super::{DnsSnapshot, Gateway, IpFamily, Platform, PlatformError, TunParams};
use crate::protocol::InterfaceName;
use async_trait::async_trait;
use core_foundation::{array::CFArray, base::TCFType, dictionary::CFDictionary, string::CFString};
use ipnetwork::IpNetwork;
use route::Hop;
use std::io;
use std::net::IpAddr;
use std::time::Duration;
use system_configuration::dynamic_store::{SCDynamicStore, SCDynamicStoreBuilder};
use tracing::{debug, info};

/// Bounds `ifconfig`, which answers at once or not at all.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a closed `utun` may take to disappear before its name is considered taken.
const LINK_GONE: Duration = Duration::from_secs(2);

/// Our entry in the system configuration store. It lives until it is removed or the machine
/// restarts, not until this process ends — which is why it is journalled.
const DNS_KEY: &str = "State:/Network/Service/dev.okhsunrog.floppa-vpn/DNS";

pub struct MacosPlatform;

impl MacosPlatform {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MacosPlatform {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether this process may create a tunnel at all.
pub(crate) fn is_root() -> bool {
    // SAFETY: reads this process's own effective uid and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) const NEEDS_ROOT: &str = "creating a tunnel on macOS requires administrator rights: install the service once with \
     `sudo floppa service install`, or run this command with sudo";

fn index_of(iface: &str) -> Option<u32> {
    let name = std::ffi::CString::new(iface).ok()?;
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    match unsafe { libc::if_nametoindex(name.as_ptr()) } {
        0 => None,
        index => Some(index),
    }
}

fn name_of(index: u32) -> Option<String> {
    let mut buffer = [0u8; libc::IF_NAMESIZE];
    // SAFETY: the buffer is the size this call requires, and is only read when it succeeded.
    if unsafe { libc::if_indextoname(index, buffer.as_mut_ptr().cast()) }.is_null() {
        return None;
    }
    std::ffi::CStr::from_bytes_until_nul(&buffer)
        .ok()
        .map(|name| name.to_string_lossy().into_owned())
}

/// Whether an interface is a tunnel — ours or another VPN's — rather than a network under one.
pub(crate) fn is_tunnel(index: u32) -> bool {
    name_of(index).is_none_or(|name| {
        ["utun", "ipsec", "ppp", "tun", "tap", "gif", "stf"]
            .iter()
            .any(|kind| name.starts_with(kind))
    })
}

fn failed(what: impl std::fmt::Display, error: io::Error) -> PlatformError {
    let detail = format!("{what}: {error}");
    match error.kind() {
        io::ErrorKind::PermissionDenied => PlatformError::PermissionDenied(detail),
        _ => PlatformError::Failed(detail),
    }
}

async fn ifconfig(args: &[&str]) -> Result<(), PlatformError> {
    debug!("Running ifconfig: {args:?}");
    let output = tokio::time::timeout(
        COMMAND_TIMEOUT,
        tokio::process::Command::new("/sbin/ifconfig")
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| PlatformError::Failed("ifconfig timed out".into()))?
    .map_err(|e| PlatformError::Unavailable(format!("failed to run ifconfig: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(PlatformError::Failed(format!(
        "ifconfig {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

fn table(family: IpFamily) -> Result<Vec<route::Route>, PlatformError> {
    route::table(family).map_err(|e| failed("reading the routing table", e))
}

fn family_of(network: &IpNetwork) -> IpFamily {
    IpFamily::of(network.ip())
}

fn host(address: IpAddr) -> IpNetwork {
    IpNetwork::from(address)
}

/// A route the machine already has to `endpoint` that the tunnel's own cannot take over.
///
/// The tunnel claims `/1`s, so anything longer keeps winning: a server on this machine, on the
/// local network, or behind a static route is reached as before. Pinning such an address to the
/// default gateway would send it the wrong way.
fn already_reachable(routes: &[route::Route], endpoint: IpAddr) -> bool {
    route::best(routes, endpoint).is_some_and(|r| r.destination.prefix() > 1)
}

fn store() -> Result<SCDynamicStore, PlatformError> {
    SCDynamicStoreBuilder::new("floppa-vpn")
        .build()
        .ok_or_else(|| {
            PlatformError::Failed("cannot open the system configuration store".to_string())
        })
}

fn set_dns(servers: &[IpAddr]) -> Result<(), PlatformError> {
    let addresses: Vec<CFString> = servers
        .iter()
        .map(|s| CFString::new(&s.to_string()))
        .collect();
    // The empty domain matches every name, which puts these servers ahead of the default
    // resolver. Another VPN's resolver for its own domain is more specific and keeps working.
    let domains = [CFString::new("")];
    let entry = CFDictionary::from_CFType_pairs(&[
        (
            CFString::from_static_string("ServerAddresses"),
            CFArray::from_CFTypes(&addresses).as_CFType(),
        ),
        (
            CFString::from_static_string("SupplementalMatchDomains"),
            CFArray::from_CFTypes(&domains).as_CFType(),
        ),
    ]);
    if store()?.set(DNS_KEY, entry.to_untyped()) {
        Ok(())
    } else {
        Err(PlatformError::Failed(
            "the system configuration store refused the DNS servers".to_string(),
        ))
    }
}

fn clear_dns() -> Result<(), PlatformError> {
    let store = store()?;
    // Removing a key that is not there also reports failure, so look at the result instead.
    if store.get(DNS_KEY).is_none() || store.remove(DNS_KEY) || store.get(DNS_KEY).is_none() {
        Ok(())
    } else {
        Err(PlatformError::Failed(
            "the system configuration store kept our DNS servers".to_string(),
        ))
    }
}

#[async_trait]
impl Platform for MacosPlatform {
    fn tun_params(&self) -> TunParams {
        TunParams::default()
    }

    async fn preflight(&self) -> Result<(), PlatformError> {
        if is_root() {
            Ok(())
        } else {
            Err(PlatformError::PermissionDenied(NEEDS_ROOT.to_string()))
        }
    }

    async fn prepare_link(&self, iface: &InterfaceName) -> Result<(), PlatformError> {
        // The name is free once the last descriptor of the previous tunnel is closed. On a
        // reconnect that was a moment ago.
        let deadline = tokio::time::Instant::now() + LINK_GONE;
        while index_of(iface.as_str()).is_some() {
            if tokio::time::Instant::now() >= deadline {
                return Err(PlatformError::Failed(format!(
                    "interface {iface} is already in use by another program"
                )));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    async fn release_link(&self, iface: &InterfaceName) -> Result<(), PlatformError> {
        debug!("macOS: {iface} is released with the backend");
        Ok(())
    }

    async fn configure_mtu(&self, iface: &InterfaceName, mtu: u16) -> Result<(), PlatformError> {
        ifconfig(&[iface.as_str(), "mtu", &mtu.to_string()]).await
    }

    async fn configure_address(
        &self,
        iface: &InterfaceName,
        addr: IpNetwork,
    ) -> Result<(), PlatformError> {
        info!("Configuring address {addr} on interface {iface}");
        let address = addr.to_string();
        let own = addr.ip().to_string();
        if addr.is_ipv4() {
            // Point-to-point: the far end is named too, and naming ourselves is the convention.
            ifconfig(&[iface.as_str(), "inet", &address, &own, "alias"]).await?;
        } else {
            ifconfig(&[iface.as_str(), "inet6", &address, "alias"]).await?;
        }
        ifconfig(&[iface.as_str(), "up"]).await
    }

    async fn deconfigure_address(
        &self,
        iface: &InterfaceName,
        _addr: IpNetwork,
    ) -> Result<(), PlatformError> {
        // As on Windows: Step::StartBackend sits below this one on the stack, and closing the
        // descriptor destroys the interface with everything on it.
        debug!("macOS: the address on {iface} is released with the interface");
        Ok(())
    }

    async fn default_gateway(&self, family: IpFamily) -> Result<Option<Gateway>, PlatformError> {
        Ok(route::underlying_default(&table(family)?, is_tunnel).and_then(|r| r.gateway))
    }

    async fn interface_index(&self, iface: &InterfaceName) -> Option<u32> {
        index_of(iface.as_str())
    }

    async fn add_endpoint_route(
        &self,
        endpoint: IpAddr,
        gateway: Option<&Gateway>,
    ) -> Result<(), PlatformError> {
        let routes = table(IpFamily::of(endpoint))?;
        if already_reachable(&routes, endpoint) {
            info!("{endpoint} already has a more specific route; not pinning it");
            return Ok(());
        }
        let gateway = *gateway.ok_or_else(|| {
            PlatformError::Failed("no default gateway; cannot pin the endpoint route".to_string())
        })?;
        info!("Adding endpoint route: {endpoint} via {gateway}");
        route::add(host(endpoint), Hop::Gateway(gateway))
            .map_err(|e| failed(format!("adding a route to {endpoint} via {gateway}"), e))
    }

    async fn remove_endpoint_route(
        &self,
        endpoint: IpAddr,
        gateway: Option<&Gateway>,
    ) -> Result<(), PlatformError> {
        // Without a gateway nothing was added. With one, only the route that goes through it is
        // ours: after a move to another network, somebody else's may stand in its place.
        let Some(gateway) = gateway else {
            return Ok(());
        };
        let ours = table(IpFamily::of(endpoint))?.into_iter().any(|r| {
            r.host
                && !r.scoped
                && !r.transient
                && r.destination.ip() == endpoint
                && r.gateway == Some(*gateway)
        });
        if !ours {
            debug!("no endpoint route to {endpoint} via {gateway} to remove");
            return Ok(());
        }
        info!("Removing endpoint route: {endpoint}");
        gone(
            route::delete(host(endpoint), Hop::Gateway(*gateway)),
            endpoint,
        )
    }

    async fn add_routes(
        &self,
        iface: &InterfaceName,
        routes: &[IpNetwork],
        if_index: Option<u32>,
    ) -> Result<(), PlatformError> {
        if routes.is_empty() {
            return Ok(());
        }
        let index = if_index
            .or_else(|| index_of(iface.as_str()))
            .ok_or_else(|| PlatformError::Failed(format!("interface {iface} not found")))?;
        info!("Adding {} routes via interface {iface}", routes.len());
        for network in routes {
            route::add(*network, Hop::Interface(index)).map_err(|e| {
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return failed(format!("adding a route to {network}"), e);
                }
                // The usual cause is another full-tunnel VPN, so name what holds the route.
                let holder = table(family_of(network))
                    .ok()
                    .and_then(|t| {
                        t.into_iter()
                            .find(|r| !r.scoped && r.destination == *network)
                    })
                    .and_then(|r| name_of(r.if_index))
                    .unwrap_or_else(|| "another interface".to_string());
                PlatformError::Failed(format!(
                    "{network} is already routed through {holder}; another VPN is probably active"
                ))
            })?;
        }
        Ok(())
    }

    async fn remove_routes(
        &self,
        iface: &InterfaceName,
        routes: &[IpNetwork],
        if_index: Option<u32>,
    ) -> Result<(), PlatformError> {
        // An interface that is gone took its routes with it, and one that came back under the
        // same name has another index and is not the one these were added to.
        let Some(index) = index_of(iface.as_str()).filter(|now| if_index.is_none_or(|i| i == *now))
        else {
            debug!("macOS: {iface} is gone, and its routes with it");
            return Ok(());
        };
        info!("Removing {} routes via interface {iface}", routes.len());
        for family in [IpFamily::V4, IpFamily::V6] {
            let wanted: Vec<&IpNetwork> =
                routes.iter().filter(|r| family_of(r) == family).collect();
            if wanted.is_empty() {
                continue;
            }
            let present = table(family)?;
            for network in wanted {
                if present
                    .iter()
                    .any(|r| !r.scoped && r.if_index == index && r.destination == *network)
                {
                    gone(route::delete(*network, Hop::Interface(index)), network)?;
                }
            }
        }
        Ok(())
    }

    async fn capture_dns(
        &self,
        _iface: &InterfaceName,
        _if_index: Option<u32>,
    ) -> Result<DnsSnapshot, PlatformError> {
        Ok(DnsSnapshot::OwnEntry)
    }

    async fn configure_dns(
        &self,
        _iface: &InterfaceName,
        servers: &[IpAddr],
        _if_index: Option<u32>,
    ) -> Result<(), PlatformError> {
        if servers.is_empty() {
            return Ok(());
        }
        info!("Configuring DNS servers: {servers:?}");
        set_dns(servers)
    }

    async fn restore_dns(
        &self,
        _iface: &InterfaceName,
        _snapshot: &DnsSnapshot,
        _if_index: Option<u32>,
    ) -> Result<(), PlatformError> {
        info!("Removing the tunnel's DNS servers");
        clear_dns()
    }

    async fn ipv6_enabled(&self) -> bool {
        true
    }
}

/// A deletion that found nothing to delete got what it wanted.
fn gone(result: io::Result<()>, what: impl std::fmt::Display) -> Result<(), PlatformError> {
    match result {
        Err(e) if e.raw_os_error() != Some(libc::ESRCH) => {
            Err(failed(format!("removing the route to {what}"), e))
        }
        _ => Ok(()),
    }
}
