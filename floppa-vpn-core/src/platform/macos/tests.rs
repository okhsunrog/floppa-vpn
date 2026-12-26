use super::*;
use crate::platform::macos::route::{Route, best, underlying_default};

fn route(destination: &str, gateway: Option<&str>, if_index: u32) -> Route {
    Route {
        destination: destination.parse().unwrap(),
        gateway: gateway.map(|g| g.parse().unwrap()),
        if_index,
        scoped: false,
        host: destination.ends_with("/32"),
        transient: false,
    }
}

const WIFI: u32 = 11;
const ETHERNET: u32 = 12;
const VPN: u32 = 20;

fn tunnel(index: u32) -> bool {
    index == VPN
}

#[test]
fn the_default_under_a_vpn_is_the_networks_own() {
    let scoped = |r: Route| Route { scoped: true, ..r };
    // A full-tunnel VPN took the ordinary default; the network is left with a scoped one.
    let routes = [
        route("0.0.0.0/0", Some("10.8.0.1"), VPN),
        scoped(route("0.0.0.0/0", Some("192.168.1.1"), WIFI)),
    ];
    assert_eq!(underlying_default(&routes, tunnel).unwrap().if_index, WIFI);
    // With two networks the ordinary one is the primary, whatever order they are listed in.
    let routes = [
        scoped(route("0.0.0.0/0", Some("192.168.1.1"), WIFI)),
        route("0.0.0.0/0", Some("10.0.0.1"), ETHERNET),
    ];
    assert_eq!(
        underlying_default(&routes, tunnel).unwrap().if_index,
        ETHERNET
    );
    assert!(underlying_default(&[route("0.0.0.0/0", None, VPN)], tunnel).is_none());
}

#[test]
fn only_an_endpoint_the_tunnel_would_capture_is_pinned() {
    let routes = [
        route("0.0.0.0/0", Some("192.168.1.1"), WIFI),
        route("192.168.1.0/24", None, WIFI),
        route("127.0.0.0/8", None, 1),
        // The kernel's own note of a recent conversation. It goes when the tunnel's routes come.
        Route {
            transient: true,
            ..route("203.0.113.5/32", Some("192.168.1.1"), WIFI)
        },
    ];
    let reachable = |ip: &str| already_reachable(&routes, ip.parse().unwrap());
    assert!(reachable("127.0.0.1"));
    assert!(reachable("192.168.1.40"));
    assert!(!reachable("198.51.100.1"));
    assert!(!reachable("203.0.113.5"));
    assert_eq!(
        best(&routes, "192.168.1.40".parse().unwrap())
            .unwrap()
            .destination
            .prefix(),
        24
    );
}

#[test]
fn the_live_table_has_loopback() {
    let routes = route::table(IpFamily::V4).unwrap();
    let loopback = index_of("lo0").unwrap();
    assert_eq!(
        best(&routes, "127.0.0.1".parse().unwrap())
            .unwrap()
            .if_index,
        loopback
    );
    assert!(!is_tunnel(loopback));
    // Every interface index in the table has to be a real one, or the parser lost its place.
    assert!(routes.iter().all(|r| name_of(r.if_index).is_some()));
}

/// Changes the machine's routing table: root, and one at a time.
#[tokio::test]
#[ignore = "needs root and a default route"]
async fn the_endpoint_pin_is_added_once_and_removed_by_its_gateway() {
    let platform = MacosPlatform::new();
    let endpoint: IpAddr = "203.0.113.77".parse().unwrap();
    let pinned = || {
        route::table(IpFamily::V4)
            .unwrap()
            .into_iter()
            .find(|r| r.host && !r.transient && r.destination.ip() == endpoint)
    };
    let gateway = platform.default_gateway(IpFamily::V4).await.unwrap();
    let gateway = gateway.expect("a default route");

    platform
        .add_endpoint_route(endpoint, Some(&gateway))
        .await
        .unwrap();
    assert_eq!(pinned().unwrap().gateway, Some(gateway));

    // Recorded on another network: the route standing there now is not the one to remove.
    let elsewhere: Gateway = "203.0.113.1".parse().unwrap();
    platform
        .remove_endpoint_route(endpoint, Some(&elsewhere))
        .await
        .unwrap();
    assert!(pinned().is_some());

    for _ in 0..2 {
        platform
            .remove_endpoint_route(endpoint, Some(&gateway))
            .await
            .unwrap();
        assert!(pinned().is_none());
    }
}

#[tokio::test]
#[ignore = "needs root and a default route"]
async fn a_taken_prefix_is_refused_and_names_its_holder() {
    let platform = MacosPlatform::new();
    let network: IpNetwork = "203.0.113.0/24".parse().unwrap();
    let loopback = index_of("lo0").unwrap();
    route::add(network, Hop::Interface(loopback)).unwrap();
    let refused = platform
        .add_routes(&InterfaceName::default(), &[network], Some(loopback))
        .await;
    route::delete(network, Hop::Interface(loopback)).unwrap();
    assert!(matches!(refused, Err(PlatformError::Failed(why)) if why.contains("lo0")));
}
