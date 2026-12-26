//! The far end of a tunnel, for checking a client on a machine that has nothing else to talk to.
//!
//! One unprivileged process on loopback: an AmneziaWG peer and a VLESS+REALITY server. Nothing is
//! forwarded anywhere. Pings and DNS questions that arrive through the first are answered here,
//! and every connection through the second ends at one local HTTP server — so an answer proves the
//! packet went through the tunnel, and no address in these tests has to exist.
//!
//! `tunnel_test_server <dir>` writes `awg.conf` and `vless.txt` for the client into `<dir>`, prints
//! `READY` and serves until it is killed. `tests/macos/tunnel.py` drives it.

use floppa_tunnel_config::{AwgObfuscation, device::awg_config};
use gotatun::device::{DeviceBuilder, Peer};
use gotatun::packet::{Ip, Packet, PacketBufPool};
use gotatun::tun::{IpRecv, IpSend, MtuWatcher};
use gotatun::x25519;
use shoes_lite::address::{NetLocation, NetLocationMask};
use shoes_lite::client_proxy_selector::{ClientProxySelector, ConnectAction, ConnectRule};
use shoes_lite::reality::{self, RealityServerTarget};
use shoes_lite::resolver::{NativeResolver, Resolver};
use shoes_lite::tcp::chain_builder::{build_client_proxy_chain, build_direct_chain_group};
use shoes_lite::tcp::tcp_handler::TcpServerHandler;
use shoes_lite::tcp::tcp_server::process_stream;
use shoes_lite::tls_server_handler::{
    InnerProtocol, TlsServerHandler, TlsServerTarget, VisionVlessConfig,
};
use std::io;
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

type Error = Box<dyn std::error::Error>;

/// What every name resolves to through the tunnel. A documentation address: getting it from the
/// system resolver means the question reached this process.
const RESOLVED: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 7);
const HTTP_BODY: &str = "through the tunnel";
const SNI: &str = "camouflage.floppa.test";
const USER: [u8; 16] = [
    0x6f, 0x1c, 0x2a, 0x5e, 0x3b, 0x7d, 0x4c, 0x11, 0x9a, 0x20, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa,
];
const USER_TEXT: &str = "6f1c2a5e-3b7d-4c11-9a20-5566778899aa";

#[tokio::main]
async fn main() -> Result<(), Error> {
    let dir = std::env::args().nth(1).ok_or("directory required")?;
    let dir = Path::new(&dir);
    let _awg = serve_amneziawg(dir).await?;
    serve_vless(dir).await?;
    println!("READY");
    std::future::pending().await
}

async fn serve_amneziawg(dir: &Path) -> Result<impl Sized, Error> {
    let server = key()?;
    let client = key()?;
    let port = std::net::UdpSocket::bind("0.0.0.0:0")?.local_addr()?.port();
    let awg = AwgObfuscation::default();

    let (tx, rx) = mpsc::unbounded_channel();
    let device = DeviceBuilder::new()
        .with_default_udp()
        .with_ip_pair(Inside(tx), Replies(rx))
        .with_listen_port(port)
        .with_private_key(server.clone())
        .with_peer(
            Peer::new(x25519::PublicKey::from(&client)).with_allowed_ip("10.77.0.2/32".parse()?),
        )
        .with_awg(awg_config(&awg)?)
        .build()
        .await?;

    std::fs::write(
        dir.join("awg.conf"),
        format!(
            "[Interface]\nPrivateKey = {}\nAddress = 10.77.0.2/32\nDNS = 10.77.0.1\nMTU = 1280\n\
             Jc = {}\nJmin = {}\nJmax = {}\nS1 = {}\nS2 = {}\nS3 = {}\nS4 = {}\n\
             H1 = {}\nH2 = {}\nH3 = {}\nH4 = {}\nI1 = {}\n\n\
             [Peer]\nPublicKey = {}\nEndpoint = 127.0.0.1:{port}\nAllowedIPs = 0.0.0.0/0\n\
             PersistentKeepalive = 5\n",
            floppa_tunnel_config::SecretKey::from_bytes(client.to_bytes()).to_base64(),
            awg.jc,
            awg.jmin,
            awg.jmax,
            awg.s1,
            awg.s2,
            awg.s3,
            awg.s4,
            awg.h1,
            awg.h2,
            awg.h3,
            awg.h4,
            awg.i1,
            floppa_tunnel_config::PublicKey::from_bytes(
                x25519::PublicKey::from(&server).to_bytes()
            ),
        ),
    )?;
    Ok(device)
}

fn key() -> Result<x25519::StaticSecret, Error> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(x25519::StaticSecret::from(bytes))
}

/// Packets that came out of the tunnel.
struct Inside(mpsc::UnboundedSender<Packet<Ip>>);
/// What goes back into it.
struct Replies(mpsc::UnboundedReceiver<Packet<Ip>>);

impl IpSend for Inside {
    async fn send(&mut self, packet: Packet<Ip>) -> io::Result<()> {
        if let Some(reply) = answer(packet) {
            let _ = self.0.send(reply);
        }
        Ok(())
    }
}

impl IpRecv for Replies {
    async fn recv<'a>(
        &'a mut self,
        _pool: &mut PacketBufPool,
    ) -> io::Result<impl Iterator<Item = Packet<Ip>> + Send + 'a> {
        match self.0.recv().await {
            Some(packet) => Ok(std::iter::once(packet)),
            None => std::future::pending().await,
        }
    }

    fn mtu(&self) -> MtuWatcher {
        MtuWatcher::new(1280)
    }
}

const IP_HEADER: usize = 20;
const UDP_HEADER: usize = 8;

/// The reply to a ping or a DNS question, as if the address it was sent to had answered.
fn answer(packet: Packet<Ip>) -> Option<Packet<Ip>> {
    const ICMP: u8 = 1;
    const UDP: u8 = 17;

    let mut packet = packet.into_bytes();
    let raw = packet.buf_mut();
    if raw.len() < IP_HEADER + UDP_HEADER || raw[0] != 0x45 {
        return None;
    }
    raw.truncate(usize::from(u16::from_be_bytes([raw[2], raw[3]])));
    match raw[9] {
        ICMP if raw[IP_HEADER] == 8 => {
            raw[IP_HEADER] = 0;
            put_checksum(&mut raw[IP_HEADER..], 2);
        }
        UDP if raw[IP_HEADER + 2..IP_HEADER + 4] == 53u16.to_be_bytes() => {
            let reply = dns_reply(&raw[IP_HEADER + UDP_HEADER..])?;
            raw.truncate(IP_HEADER + UDP_HEADER);
            raw.extend_from_slice(&reply);
            let (total, datagram) = (raw.len() as u16, (raw.len() - IP_HEADER) as u16);
            raw[2..4].copy_from_slice(&total.to_be_bytes());
            let udp = &mut raw[IP_HEADER..];
            let (source, destination) = udp[..4].split_at_mut(2);
            source.swap_with_slice(destination);
            udp[4..6].copy_from_slice(&datagram.to_be_bytes());
            // Over IPv4 a zero checksum means there is none.
            udp[6..8].fill(0);
        }
        _ => return None,
    }
    let (source, destination) = raw[12..IP_HEADER].split_at_mut(4);
    source.swap_with_slice(destination);
    put_checksum(&mut raw[..IP_HEADER], 10);
    packet.try_into_ip().ok()
}

fn dns_reply(question: &[u8]) -> Option<Vec<u8>> {
    const HEADER: usize = 12;
    const A: [u8; 2] = [0, 1];

    let mut end = HEADER;
    while *question.get(end)? != 0 {
        end += usize::from(question[end]) + 1;
    }
    let kind: [u8; 2] = question.get(end + 1..end + 3)?.try_into().ok()?;
    let asked = question.get(HEADER..end + 5)?;
    let answers = u8::from(kind == A);

    let mut reply = question[..2].to_vec();
    reply.extend([0x81, 0x80, 0, 1, 0, answers, 0, 0, 0, 0]);
    reply.extend(asked);
    if answers == 1 {
        // The name by reference to the question, type A, class IN, a minute, four bytes.
        reply.extend([0xc0, HEADER as u8, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        reply.extend(RESOLVED.octets());
    }
    Some(reply)
}

/// Fill in the Internet checksum of `data` at `at`.
fn put_checksum(data: &mut [u8], at: usize) {
    data[at..at + 2].fill(0);
    let mut sum: u32 = data
        .chunks(2)
        .map(|pair| u32::from(pair[0]) << 8 | u32::from(*pair.get(1).unwrap_or(&0)))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    data[at..at + 2].copy_from_slice(&(!(sum as u16)).to_be_bytes());
}

async fn serve_vless(dir: &Path) -> Result<(), Error> {
    let http = serve_http().await?;
    let camouflage = serve_camouflage().await?;
    let resolver: Arc<dyn Resolver> = Arc::new(NativeResolver::new());

    let (private, public) = reality::generate_keypair()?;
    let short_id = "0123456789abcdef";
    let target = RealityServerTarget {
        private_key: reality::decode_private_key(&private)?,
        short_ids: vec![reality::decode_short_id(short_id)?],
        // REALITY insists on a name here.
        dest: NetLocation::from_str(&format!("localhost:{camouflage}"), None)?,
        max_time_diff: Some(60_000),
        min_client_version: None,
        max_client_version: None,
        cipher_suites: reality::DEFAULT_CIPHER_SUITES.to_vec(),
        // Whatever was asked for, the answer comes from the local HTTP server.
        effective_selector: Arc::new(ClientProxySelector::new(vec![ConnectRule::new(
            vec![NetLocationMask::ANY],
            ConnectAction::new_allow(
                Some(NetLocation::from_str(&format!("127.0.0.1:{http}"), None)?),
                build_direct_chain_group(resolver.clone()),
            ),
        )])),
        inner_protocol: InnerProtocol::VisionVless(VisionVlessConfig {
            authenticator: Arc::new(shoes_lite::vless::SingleUserAuthenticator::new(
                USER.to_vec().into(),
            )),
            udp_enabled: true,
            fallback: None,
        }),
        dest_client_chain: build_client_proxy_chain(
            shoes_lite::option_util::OneOrSome::One(shoes_lite::config::ClientChainHop::Single(
                shoes_lite::config::ConfigSelection::Config(
                    shoes_lite::config::ClientConfig::default(),
                ),
            )),
            resolver.clone(),
        ),
    };
    let mut targets = rustc_hash::FxHashMap::default();
    targets.insert(SNI.to_string(), TlsServerTarget::Reality(target));
    let handler: Arc<dyn TcpServerHandler> =
        Arc::new(TlsServerHandler::new(targets, None, None, resolver.clone()));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (handler, resolver) = (handler.clone(), resolver.clone());
            tokio::spawn(async move {
                if let Err(e) = process_stream(stream, handler, resolver).await {
                    eprintln!("VLESS connection: {e}");
                }
            });
        }
    });

    std::fs::write(
        dir.join("vless.txt"),
        format!(
            "vless://{USER_TEXT}@127.0.0.1:{port}?encryption=none&flow=xtls-rprx-vision\
             &security=reality&sni={SNI}&fp=chrome&pbk={public}&sid={short_id}&type=tcp#test\n"
        ),
    )?;
    Ok(())
}

async fn serve_http() -> Result<u16, Error> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = stream.read(&mut [0u8; 4096]).await;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{HTTP_BODY}",
                    HTTP_BODY.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    Ok(port)
}

/// The real TLS 1.3 site REALITY borrows its handshake from.
async fn serve_camouflage() -> Result<u16, Error> {
    use tokio_rustls::{TlsAcceptor, rustls};

    let signed = rcgen::generate_simple_self_signed(vec![SNI.to_string()])?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(
        vec![signed.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der()).into(),
    )?;
    let acceptor = TlsAcceptor::from(Arc::new(config));
    // Both families, since `localhost` may resolve to either.
    let listener = TcpListener::bind("[::]:0").await?;
    let port = listener.local_addr()?.port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                if let Ok(mut stream) = acceptor.accept(stream).await {
                    let _ = stream.read(&mut [0u8; 1024]).await;
                }
            });
        }
    });
    Ok(port)
}
