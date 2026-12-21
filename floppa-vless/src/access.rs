//! A single authenticated VLESS request owns one TCP stream or fixed UDP destination.
//! Keep the authentication result scoped to that request, never to a worker thread.
use ipnetwork::Ipv4Network;
use shoes_lite::{
    address::{Address, NetLocation, NetLocationMask},
    client_proxy_selector::{ClientProxySelector, ConnectAction, ConnectRule},
    config::{ClientChain, ClientChainHop, ClientConfig, ConfigSelection},
    option_util::{NoneOrSome, OneOrSome},
    resolver::{Resolver, resolve_single_address},
    tcp::{chain_builder::build_client_chain_group, tcp_handler::Revocation},
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

#[derive(Debug, Clone)]
pub struct Grants {
    pub networks: Vec<Ipv4Network>,
    pub deadline: Instant,
}

impl Grants {
    fn permits(&self, ip: Ipv4Addr) -> bool {
        Instant::now() < self.deadline && self.networks.iter().any(|net| net.contains(ip))
    }
}

struct Lease {
    ip: Ipv4Addr,
    grants: watch::Receiver<Grants>,
}

impl Lease {
    async fn revoked(mut self) {
        loop {
            let deadline = {
                let current = self.grants.borrow_and_update();
                if !current.permits(self.ip) {
                    return;
                }
                current.deadline
            };
            tokio::select! {
                result = self.grants.changed() => if result.is_err() { return; },
                _ = sleep_until(deadline) => {}
            }
        }
    }
}

pub fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

pub fn private_selector(
    resolver: Arc<dyn Resolver>,
    mark: std::num::NonZeroU32,
) -> Arc<ClientProxySelector> {
    let client = ClientConfig {
        fwmark: Some(mark.get()),
        ..Default::default()
    };
    let chain = ClientChain {
        hops: OneOrSome::One(ClientChainHop::Single(ConfigSelection::Config(client))),
    };
    let group = build_client_chain_group(NoneOrSome::One(chain), resolver);
    Arc::new(ClientProxySelector::new(vec![ConnectRule::new(
        vec![NetLocationMask::ANY],
        ConnectAction::new_allow(None, group),
    )]))
}

pub async fn authorize(
    grants: watch::Receiver<Grants>,
    private: Option<&Arc<ClientProxySelector>>,
    target: &mut NetLocation,
    selector: &mut Arc<ClientProxySelector>,
    resolver: &Arc<dyn Resolver>,
) -> io::Result<Option<Revocation>> {
    let addr = resolve_single_address(resolver, target).await?;
    // Pin the actual endpoint. No second DNS lookup after authorization.
    let ip = addr.ip().to_canonical();
    *target = NetLocation::new(
        match ip {
            IpAddr::V4(ip) => Address::Ipv4(ip),
            IpAddr::V6(ip) => Address::Ipv6(ip),
        },
        target.port(),
    );
    if let Some(ip) = private_destination(ip)? {
        if !grants.borrow().permits(ip) || grants.has_changed().is_err() {
            return Err(denied());
        }
        *selector = private.ok_or_else(denied)?.clone();
        return Ok(Some(Box::pin(Lease { ip, grants }.revoked())));
    }
    Ok(None)
}

fn private_destination(ip: IpAddr) -> io::Result<Option<Ipv4Addr>> {
    match ip {
        IpAddr::V4(ip) if ip.is_private() => Ok(Some(ip)),
        // The local stub and database exceptions in OUTPUT are for the proxy itself.
        IpAddr::V4(ip)
            if ip.is_loopback()
                || ip.is_link_local()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 224
                || (u32::from(ip) >> 22 == u32::from(Ipv4Addr::new(100, 64, 0, 0)) >> 22) =>
        {
            Err(denied())
        }
        // Private grants are IPv4 only. Do not admit IPv6 local or transition addresses.
        IpAddr::V6(ip) if ip.segments()[0] >> 13 != 1 || ip.segments()[0] == 0x2002 => {
            Err(denied())
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{MultiUserAuthenticator, RegistryUser};
    use shoes_lite::vless::VlessAuthenticator;
    use std::{net::SocketAddr, pin::Pin, time::Duration};

    #[derive(Debug)]
    struct Fixture;
    impl Resolver for Fixture {
        fn resolve_location(
            &self,
            _: &NetLocation,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>> {
            Box::pin(async { Ok(vec!["10.66.66.2:3034".parse().unwrap()]) })
        }
    }
    fn user(id: u8, allowed: bool) -> RegistryUser {
        RegistryUser {
            uuid: [id; 16],
            user_id: id.into(),
            speed_limit_mbps: None,
            grants: Grants {
                networks: if allowed {
                    vec!["10.66.66.0/24".parse().unwrap()]
                } else {
                    vec![]
                },
                deadline: Instant::now() + Duration::from_secs(60),
            },
        }
    }

    fn registry() -> MultiUserAuthenticator {
        MultiUserAuthenticator::new(
            Some(private_selector(Arc::new(Fixture), 1.try_into().unwrap())),
            vec![
                "10.66.66.0/24".parse().unwrap(),
                "10.65.65.0/24".parse().unwrap(),
            ],
        )
    }

    async fn route(
        auth: &MultiUserAuthenticator,
        id: u8,
        address: &str,
    ) -> io::Result<Option<Revocation>> {
        let mut target = NetLocation::from_str(address, Some(3034)).unwrap();
        let public = Arc::new(ClientProxySelector::new(vec![]));
        let mut selector = public.clone();
        let resolver: Arc<dyn Resolver> = Arc::new(Fixture);
        let lease = auth
            .authorize_destination(&[id; 16], &mut target, &mut selector, &resolver)
            .await?;
        assert!(target.to_socket_addr_nonblocking().is_some());
        if address == "mira.test" {
            assert_eq!(target.to_string(), "10.66.66.2:3034");
        }
        assert_eq!(Arc::ptr_eq(&public, &selector), lease.is_none());
        Ok(lease)
    }

    #[tokio::test]
    async fn grants_are_session_scoped_and_dns_is_pinned() {
        let auth = registry();
        auth.sync_users(vec![user(1, true), user(2, false)]);
        let (allowed, denied) =
            tokio::join!(route(&auth, 1, "mira.test"), route(&auth, 2, "mira.test"));
        assert!(allowed.unwrap().is_some());
        assert!(denied.is_err());
        let disabled = MultiUserAuthenticator::new(None, vec![]);
        disabled.sync_users(vec![user(1, true)]);
        assert!(route(&disabled, 1, "10.66.66.2").await.is_err());
        assert!(route(&auth, 1, "10.65.65.2").await.is_err());
        assert!(route(&auth, 2, "[::ffff:10.66.66.2]:3034").await.is_err());
        assert!(route(&auth, 2, "8.8.8.8").await.unwrap().is_none());
        assert!(route(&auth, 3, "8.8.8.8").await.is_err());
        for blocked in [
            "127.0.0.1:5432",
            "169.254.169.254",
            "100.64.0.1",
            "[::1]:53",
            "[fd00::1]:53",
        ] {
            assert!(route(&auth, 1, blocked).await.is_err());
        }
    }

    #[tokio::test]
    async fn broad_grants_do_not_open_a_subset_of_the_route() {
        let auth = registry();
        let mut grant = user(1, true);
        grant.grants.networks = vec!["10.0.0.0/8".parse().unwrap()];
        auth.sync_users(vec![grant]);
        assert!(route(&auth, 1, "10.66.66.2").await.is_err());
    }

    #[tokio::test]
    async fn existing_flows_close_on_removal_revocation_and_expiry() {
        for update in [vec![], vec![user(1, false)]] {
            let auth = registry();
            auth.sync_users(vec![user(1, true)]);
            let lease = route(&auth, 1, "10.66.66.2").await.unwrap().unwrap();
            auth.sync_users(update);
            tokio::time::timeout(Duration::from_secs(1), lease)
                .await
                .unwrap();
            assert!(route(&auth, 1, "10.66.66.2").await.is_err());
        }
        let auth = registry();
        auth.sync_users(vec![user(1, true)]);
        let lease = route(&auth, 1, "10.66.66.2").await.unwrap().unwrap();
        let mut expiring = user(1, true);
        expiring.grants.deadline = Instant::now() + Duration::from_millis(20);
        auth.sync_users(vec![expiring]);
        tokio::time::timeout(Duration::from_secs(1), lease)
            .await
            .unwrap();
        assert!(route(&auth, 1, "10.66.66.2").await.is_err());
    }
}
