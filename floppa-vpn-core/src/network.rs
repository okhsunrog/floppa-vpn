//! Desktop underlay observations. No HTTP/DNS probe: a route is evidence of a path,
//! not of Internet reachability. Failed observations are Unknown, never Offline.
//! Sampling also catches lost/coalesced OS notifications and follows USB tethering.
use crate::actor::handle::Command;
use crate::actor::types::Link;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Paths(Vec<String>);

#[cfg(any(target_os = "linux", target_os = "windows"))]
async fn output(program: &str, args: &[&str]) -> Result<Vec<u8>, ()> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).kill_on_drop(true);
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let output = tokio::time::timeout(Duration::from_secs(3), command.output())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    Ok(output.stdout)
}

#[cfg(target_os = "linux")]
async fn paths(iface: &str) -> Result<Paths, ()> {
    let links = output("ip", &["-j", "-d", "address", "show"]).await?;
    let v4 = output(
        "ip",
        &["-j", "-4", "route", "show", "table", "main", "default"],
    )
    .await?;
    let v6 = output(
        "ip",
        &["-j", "-6", "route", "show", "table", "main", "default"],
    )
    .await?;
    linux_paths(&links, &v4, &v6, iface)
}

/// The routing table and rule priorities the network helper installs (floppa-network-helper's
/// policy.rs). Kept in step by hand: the helper is a separate executable without this crate.
#[cfg(target_os = "linux")]
const POLICY_TABLE: &str = "1718382448";
#[cfg(target_os = "linux")]
const POLICY_MARK: &str = "0x666c6f70";

/// Whether a running tunnel lost the rules that send traffic into its table. Read-only (`ip`
/// needs no privileges to list), so it runs on every pass of the watcher.
#[cfg(target_os = "linux")]
async fn routing_lost() -> bool {
    let mut lost = false;
    for family in ["-4", "-6"] {
        // A family that was never set up has no table, and `ip` fails for it (status 2, "FIB
        // table does not exist"). Like any other failed look, that is not evidence of a leak.
        let Ok(routes) = output(
            "ip",
            &["-j", family, "route", "show", "table", POLICY_TABLE],
        )
        .await
        else {
            continue;
        };
        let Ok(rules) = output("ip", &["-j", family, "rule", "show"]).await else {
            continue;
        };
        lost |= linux_routing_lost(&routes, &rules) == Ok(true);
    }
    lost
}

/// A family whose Floppa table holds routes needs both rules: 31000 (more specific main
/// routes first) and 31010 (then the Floppa table). Without 31010 the table is unused and
/// traffic follows the underlay's default route. A family without routes was not set up.
#[cfg(target_os = "linux")]
fn linux_routing_lost(routes: &[u8], rules: &[u8]) -> Result<bool, ()> {
    use serde_json::Value;
    // `ip -j route show table N` prints nothing at all for a table that does not exist.
    let routes: Vec<Value> = if routes.iter().all(u8::is_ascii_whitespace) {
        Vec::new()
    } else {
        serde_json::from_slice(routes).map_err(|_| ())?
    };
    if routes.is_empty() {
        return Ok(false);
    }
    let rules: Vec<Value> = serde_json::from_slice(rules).map_err(|_| ())?;
    let present = |priority: u64| {
        rules.iter().any(|r| {
            r["priority"].as_u64() == Some(priority)
                && r.get("not").is_some()
                && r["fwmark"].as_str() == Some(POLICY_MARK)
        })
    };
    Ok(!(present(31000) && present(31010)))
}

#[cfg(target_os = "linux")]
fn linux_paths(links: &[u8], v4: &[u8], v6: &[u8], iface: &str) -> Result<Paths, ()> {
    use serde_json::Value;
    let links: Vec<Value> = serde_json::from_slice(links).map_err(|_| ())?;
    let mut paths = Vec::new();
    for (family, raw) in [(4, v4), (6, v6)] {
        let routes: Vec<Value> = serde_json::from_slice(raw).map_err(|_| ())?;
        let mut available = false;
        for route in routes {
            let Some(dev) = route["dev"].as_str() else {
                continue;
            };
            if dev == iface || dev == "lo" || route["type"].as_str().is_some_and(|t| t != "unicast")
            {
                continue;
            }
            let Some(link) = links.iter().find(|l| l["ifname"] == dev) else {
                continue;
            };
            let flags = link["flags"].as_array().ok_or(())?;
            if !flags.iter().any(|f| f == "UP")
                || link["operstate"] == "DOWN"
                || link["operstate"] == "LOWERLAYERDOWN"
            {
                continue;
            }
            if route["flags"]
                .as_array()
                .is_some_and(|f| f.iter().any(|f| f == "linkdown"))
            {
                continue;
            }
            // A tun/WireGuard corporate route is not proof of an underlying path.
            if matches!(
                link["linkinfo"]["info_kind"].as_str(),
                Some(
                    "tun"
                        | "ovpn"
                        | "wireguard"
                        | "amneziawg"
                        | "ipip"
                        | "sit"
                        | "gre"
                        | "ip6tnl"
                        | "vti"
                        | "vti6"
                )
            ) {
                continue;
            }
            available = true;
        }
        if available {
            paths.push(family.to_string());
        }
    }
    paths.sort();
    paths.dedup();
    Ok(Paths(paths))
}

#[cfg(target_os = "windows")]
async fn paths(_: &str) -> Result<Paths, ()> {
    // Physical adapters include WLAN/Ethernet/USB. Exclude virtual VPN adapters, whose
    // surviving routes must not claim connectivity in airplane mode.
    let raw = output("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference='Stop'; $ids=@(Get-NetAdapter -Physical | Where-Object Status -eq 'Up' | Select-Object -ExpandProperty ifIndex); $routes=@(Get-NetRoute | Where-Object { ($_.DestinationPrefix -eq '0.0.0.0/0' -or $_.DestinationPrefix -eq '::/0') -and $ids.Contains($_.InterfaceIndex) }); if ($routes.Count -gt 0) { $active=@($routes.InterfaceIndex); @(@($routes | ForEach-Object { '{0}:{1}:{2}:{3}' -f $_.AddressFamily,$_.InterfaceIndex,$_.NextHop,$_.RouteMetric }) + @(Get-NetIPAddress | Where-Object { $active.Contains($_.InterfaceIndex) } | ForEach-Object { 'ip:{0}:{1}' -f $_.InterfaceIndex,$_.IPAddress }) | Sort-Object -Unique) | ConvertTo-Json -Compress }"]).await?;
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Paths(vec![]));
    }
    let value: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| ())?;
    let paths = match value {
        serde_json::Value::String(s) => vec![s],
        serde_json::Value::Array(a) => a
            .into_iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or(()))
            .collect::<Result<_, _>>()?,
        serde_json::Value::Null => vec![],
        _ => return Err(()),
    };
    Ok(Paths(paths))
}

/// The next hop of each family's default route underneath any tunnel.
///
/// Read in one place with the endpoint pin ([`route::underlying_default`]), so what is watched
/// here is exactly what the pin depends on.
///
/// [`route::underlying_default`]: crate::platform::macos::route::underlying_default
#[cfg(target_os = "macos")]
async fn paths(_: &str) -> Result<Paths, ()> {
    use crate::platform::{
        IpFamily,
        macos::{is_tunnel, route},
    };
    let mut paths = Vec::new();
    for (name, family) in [("4", IpFamily::V4), ("6", IpFamily::V6)] {
        let routes = route::table(family).map_err(|_| ())?;
        if let Some(route) = route::underlying_default(&routes, is_tunnel)
            && let Some(gateway) = route.gateway
        {
            paths.push(format!("{name}:{}:{gateway}", route.if_index));
        }
    }
    Ok(Paths(paths))
}

/// Whether a tunnel set up over `before` is stranded now that the machine has `after`.
///
/// Coming back online counts even if everything looks the same: the kernel drops the pinned route
/// to the server together with the network, and without it the tunnel's own packets would enter
/// the tunnel. A second family appearing does not — IPv6 routinely arrives seconds after IPv4.
#[cfg(any(target_os = "macos", test))]
fn stranded(before: &Paths, after: &Paths) -> bool {
    !after.0.is_empty()
        && (before.0.is_empty() || before.0.iter().any(|path| !after.0.contains(path)))
}

pub(crate) async fn initial(iface: &str) -> Link {
    match paths(iface).await {
        Ok(Paths(paths)) if paths.is_empty() => Link::Offline,
        Ok(_) => Link::Online,
        Err(()) => Link::Unknown,
    }
}

#[cfg(target_os = "linux")]
struct RouteEvents(tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>);
#[cfg(target_os = "linux")]
impl RouteEvents {
    fn subscribe() -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        // Read-only rtnetlink subscription; parsing remains in the snapshot reader.
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(raw) };
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as u16;
        addr.nl_groups = (libc::RTMGRP_LINK
            | libc::RTMGRP_IPV4_IFADDR
            | libc::RTMGRP_IPV6_IFADDR
            | libc::RTMGRP_IPV4_ROUTE
            | libc::RTMGRP_IPV6_ROUTE
            | libc::RTMGRP_IPV4_RULE) as u32
            // RTNLGRP_IPV6_RULE (19) has no legacy RTMGRP_ constant.
            | 1 << (19 - 1);
        let result = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&addr as *const libc::sockaddr_nl).cast(),
                std::mem::size_of_val(&addr) as u32,
            )
        };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` is an `OwnedFd` that was just opened and bound, and moving it into the
        // `AsyncFd` gives it sole ownership: it stays open, and `as_raw_fd` keeps returning the
        // same descriptor, until the `AsyncFd` drops it.
        Ok(Self(unsafe { tokio::io::unix::AsyncFd::register(fd) }?))
    }
    async fn changed(&self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd;
        loop {
            let mut ready = self.0.readable().await?;
            match ready.try_io(|fd| {
                let mut buffer = [0u8; 8192];
                let size = unsafe {
                    libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0)
                };
                if size < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }) {
                Ok(result) => return result,
                Err(_) => continue,
            }
        }
    }
}

pub(crate) async fn watch(iface: String, tx: mpsc::Sender<Command>) {
    #[cfg(target_os = "linux")]
    let mut events = RouteEvents::subscribe().ok();
    #[cfg(target_os = "windows")]
    let events = windows_events::Events::subscribe().ok();
    #[cfg(target_os = "macos")]
    let mut events = crate::platform::macos::route::Events::subscribe().ok();
    let mut previous: Option<Paths> = None;
    let mut previous_link = Link::Unknown;
    loop {
        if tx.is_closed() {
            return;
        }
        let observation = paths(&iface).await;
        let link = match &observation {
            Ok(Paths(paths)) if paths.is_empty() => Link::Offline,
            Ok(_) => Link::Online,
            Err(()) => Link::Unknown,
        };
        if link != previous_link || previous.is_none() {
            if tx.send(Command::LinkChanged(link)).await.is_err() {
                return;
            }
            previous_link = link;
        }
        #[cfg(target_os = "linux")]
        if routing_lost().await {
            let seen_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            if tx.send(Command::RoutingLost { seen_at }).await.is_err() {
                return;
            }
        }
        if let Ok(current) = observation {
            #[cfg(target_os = "windows")]
            if !current.0.is_empty()
                && previous.as_ref().is_some_and(|old| old != &current)
                && tx.send(Command::NetworkChanged).await.is_err()
            {
                return;
            }
            #[cfg(target_os = "macos")]
            if previous.as_ref().is_some_and(|old| stranded(old, &current))
                && tx.send(Command::NetworkChanged).await.is_err()
            {
                return;
            }
            previous = Some(current);
        }
        #[cfg(target_os = "linux")]
        if let Some(source) = &events {
            tokio::select! {
                _ = tx.closed() => return,
                result = source.changed() => {
                    floppa_net::network_changed();
                    if result.is_err() { events = None; }
                },
                _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        #[cfg(target_os = "macos")]
        if let Some(source) = &events {
            tokio::select! {
                _ = tx.closed() => return,
                result = source.changed() => {
                    if result.is_err() { events = None; }
                    // Joining a network is a burst of messages; look once it has settled.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    floppa_net::network_changed();
                },
                _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        #[cfg(target_os = "windows")]
        if let Some(source) = &events {
            tokio::select! {
                _ = tx.closed() => return,
                _ = source.changed() => { floppa_net::network_changed(); },
                _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            }
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn a_tunnel_is_stranded_by_losing_its_path_not_by_gaining_one() {
        let paths = |p: &[&str]| Paths(p.iter().map(|s| s.to_string()).collect());
        let home = paths(&["4:11:192.168.1.1"]);
        assert!(!stranded(&home, &home));
        assert!(!stranded(
            &home,
            &paths(&["4:11:192.168.1.1", "6:11:fe80::1"])
        ));
        assert!(stranded(&home, &paths(&["4:11:10.0.0.1"])));
        assert!(stranded(&home, &paths(&["4:12:192.168.1.1"])));
        // Offline strands nothing yet; coming back does, even to the same network.
        assert!(!stranded(&home, &paths(&[])));
        assert!(stranded(&paths(&[]), &home));
    }
    #[test]
    fn availability_does_not_depend_on_metrics_or_address_changes() {
        let links = br#"[{"ifindex":2,"ifname":"eth0","flags":["UP"],"addr_info":[{"scope":"global","local":"192.0.2.2"}]},{"ifindex":3,"ifname":"wlan0","flags":["UP"]}]"#;
        let routes = br#"[{"dev":"wlan0","metric":600},{"dev":"eth0","metric":100}]"#;
        let before = linux_paths(links, routes, b"[]", "floppa0").unwrap();
        assert_eq!(before.0, vec!["4"]);
        let changed = String::from_utf8(links.to_vec())
            .unwrap()
            .replace("192.0.2.2", "192.0.2.3");
        assert_eq!(
            before,
            linux_paths(changed.as_bytes(), routes, b"[]", "floppa0").unwrap()
        );
        let wifi = br#"[{"dev":"wlan0","metric":50},{"dev":"eth0","metric":100}]"#;
        assert_eq!(before, linux_paths(links, wifi, b"[]", "floppa0").unwrap());
    }
    #[test]
    fn ignores_own_vpn_and_disconnected_links_but_accepts_usb_and_ipv6() {
        let links = br#"[{"ifindex":1,"ifname":"floppa0","flags":["UP"],"operstate":"UNKNOWN"},{"ifindex":2,"ifname":"usb0","flags":["UP"],"operstate":"UP"},{"ifindex":3,"ifname":"wlan0","flags":["UP"],"operstate":"DOWN"},{"ifindex":4,"ifname":"tun0","flags":["UP"],"linkinfo":{"info_kind":"tun"}}]"#;
        let routes = br#"[{"dev":"floppa0"},{"dev":"wlan0"},{"dev":"tun0"}]"#;
        assert!(
            linux_paths(links, routes, b"[]", "floppa0")
                .unwrap()
                .0
                .is_empty()
        );
        assert_eq!(
            linux_paths(
                links,
                routes,
                br#"[{"dev":"usb0","gateway":"fe80::1"}]"#,
                "floppa0"
            )
            .unwrap()
            .0
            .len(),
            1
        );
        assert!(linux_paths(b"bad", b"[]", b"[]", "floppa0").is_err());
    }
    #[test]
    fn routes_without_both_rules_are_a_leak() {
        // As printed by iproute2 for the rules the helper installs.
        let rules = br#"[{"priority":0,"src":"all","table":"local"},{"priority":31000,"not":null,"src":"all","fwmark":"0x666c6f70","table":"main","suppress_prefixlen":0,"protocol":"bgp"},{"priority":31010,"not":null,"src":"all","fwmark":"0x666c6f70","table":"1718382448","protocol":"bgp"},{"priority":32766,"src":"all","table":"main"}]"#;
        let routes =
            br#"[{"dst":"0.0.0.0/1","dev":"floppa0","protocol":"bgp","scope":"link","flags":[]}]"#;
        assert_eq!(linux_routing_lost(routes, rules), Ok(false));
        let networkd = br#"[{"priority":0,"src":"all","table":"local"},{"priority":32766,"src":"all","table":"main"}]"#;
        assert_eq!(linux_routing_lost(routes, networkd), Ok(true));
        let half = String::from_utf8(rules.to_vec())
            .unwrap()
            .replace("31010", "31011");
        assert_eq!(linux_routing_lost(routes, half.as_bytes()), Ok(true));
        // No tunnel routes, nothing to protect: disconnected, or a family that was not set up.
        assert_eq!(linux_routing_lost(b"", networkd), Ok(false));
        assert_eq!(linux_routing_lost(b"[]", networkd), Ok(false));
        assert!(linux_routing_lost(routes, b"bad").is_err());
    }
}

#[cfg(target_os = "windows")]
mod windows_events {
    use std::sync::Arc;
    use windows_sys::Win32::{
        Foundation::HANDLE, NetworkManagement::IpHelper::*, Networking::WinSock::AF_UNSPEC,
    };
    pub(super) struct Events {
        handles: [HANDLE; 3],
        notify: Box<Arc<tokio::sync::Notify>>,
    }
    // Handles are opaque registration tokens; cancellation does not have thread affinity.
    unsafe impl Send for Events {}
    unsafe impl Sync for Events {}
    unsafe extern "system" fn route(
        context: *const core::ffi::c_void,
        _: *const MIB_IPFORWARD_ROW2,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        unsafe { &*context.cast::<Arc<tokio::sync::Notify>>() }.notify_one();
    }
    unsafe extern "system" fn interface(
        context: *const core::ffi::c_void,
        _: *const MIB_IPINTERFACE_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        unsafe { &*context.cast::<Arc<tokio::sync::Notify>>() }.notify_one();
    }
    unsafe extern "system" fn address(
        context: *const core::ffi::c_void,
        _: *const MIB_UNICASTIPADDRESS_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        unsafe { &*context.cast::<Arc<tokio::sync::Notify>>() }.notify_one();
    }
    impl Events {
        pub(super) fn subscribe() -> std::io::Result<Self> {
            let mut events = Self {
                handles: [std::ptr::null_mut(); 3],
                notify: Box::new(Arc::new(tokio::sync::Notify::new())),
            };
            let context = (&*events.notify as *const Arc<tokio::sync::Notify>).cast();
            let code = unsafe {
                NotifyRouteChange2(
                    AF_UNSPEC,
                    Some(route),
                    context,
                    false,
                    &mut events.handles[0],
                )
            };
            if code != 0 {
                return Err(std::io::Error::from_raw_os_error(code as i32));
            }
            let code = unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(interface),
                    context,
                    false,
                    &mut events.handles[1],
                )
            };
            if code != 0 {
                return Err(std::io::Error::from_raw_os_error(code as i32));
            }
            let code = unsafe {
                NotifyUnicastIpAddressChange(
                    AF_UNSPEC,
                    Some(address),
                    context,
                    false,
                    &mut events.handles[2],
                )
            };
            if code != 0 {
                return Err(std::io::Error::from_raw_os_error(code as i32));
            }
            Ok(events)
        }
        pub(super) async fn changed(&self) {
            self.notify.notified().await;
        }
    }
    impl Drop for Events {
        fn drop(&mut self) {
            for handle in self.handles {
                if !handle.is_null() {
                    // Called outside callbacks. Cancellation waits for in-flight callbacks before
                    // the boxed context is freed.
                    unsafe {
                        CancelMibChangeNotify2(handle);
                    }
                }
            }
        }
    }
}
