//! The kernel's routing table, spoken to directly.
//!
//! Not through `/sbin/route`: it exits zero after a refused change and says why only in prose, so
//! a caller cannot tell "added" from "another VPN already owns that prefix". A routing socket
//! answers with an errno.

use crate::platform::{Gateway, IpFamily};
use ipnetwork::IpNetwork;
use std::io;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// One entry of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub destination: IpNetwork,
    /// The next hop, or `None` when the destination is reached directly through the interface.
    pub gateway: Option<Gateway>,
    pub if_index: u32,
    /// An interface-scoped route: only sockets bound to that interface use it. macOS keeps one
    /// default of this kind for every connected network that is not the primary one.
    pub scoped: bool,
    pub host: bool,
    /// A host entry the kernel made for itself out of a wider route. It goes away as soon as a
    /// more specific route appears, so it says nothing about where packets will go next.
    pub transient: bool,
}

/// Where a new route leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hop {
    Gateway(Gateway),
    Interface(u32),
}

const HEADER: usize = size_of::<libc::rt_msghdr>();
/// Offset of the address inside `sockaddr_in` / `sockaddr_in6`.
const V4_ADDR: usize = 4;
const V6_ADDR: usize = 8;

/// Every route of `family`, scoped ones included.
pub(crate) fn table(family: IpFamily) -> io::Result<Vec<Route>> {
    let af = match family {
        IpFamily::V4 => libc::AF_INET,
        IpFamily::V6 => libc::AF_INET6,
    };
    let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, af, libc::NET_RT_DUMP, 0];
    // The table can grow between asking for its size and reading it.
    for _ in 0..8 {
        let mut len = 0usize;
        // SAFETY: a size query: no output buffer, `len` receives the size.
        let sized = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if sized < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; len + len / 4 + 1024];
        let mut got = buf.len();
        // SAFETY: `buf` is writable for `got` bytes, and the kernel stores how much it wrote.
        let read = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast(),
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if read == 0 {
            buf.truncate(got);
            return Ok(parse(&buf, family));
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOMEM) {
            return Err(error);
        }
    }
    Err(io::Error::other("the routing table keeps changing"))
}

/// The default route the machine itself uses, not one a VPN put in front of it.
///
/// `is_tunnel` names the interfaces that are tunnels. When another VPN holds the ordinary default,
/// the network underneath is still there as a scoped one.
pub(crate) fn underlying_default(
    routes: &[Route],
    is_tunnel: impl Fn(u32) -> bool,
) -> Option<&Route> {
    let mut candidates: Vec<&Route> = routes
        .iter()
        .filter(|r| r.destination.prefix() == 0 && r.gateway.is_some() && !is_tunnel(r.if_index))
        .collect();
    candidates.sort_by_key(|r| (r.scoped, r.if_index));
    candidates.first().copied()
}

/// The route an ordinary socket would take to `address`.
pub(crate) fn best(routes: &[Route], address: IpAddr) -> Option<&Route> {
    routes
        .iter()
        .filter(|r| !r.scoped && !r.transient && r.destination.contains(address))
        .max_by_key(|r| r.destination.prefix())
}

pub(crate) fn add(destination: IpNetwork, hop: Hop) -> io::Result<()> {
    change(libc::RTM_ADD, destination, hop)
}

pub(crate) fn delete(destination: IpNetwork, hop: Hop) -> io::Result<()> {
    change(libc::RTM_DELETE, destination, hop)
}

fn socket() -> io::Result<OwnedFd> {
    // SAFETY: plain socket creation; the result is checked before it is owned.
    let raw = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just opened and nothing else holds it.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: `fd` is a valid descriptor. macOS has no `SOCK_CLOEXEC`.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn change(kind: libc::c_int, destination: IpNetwork, hop: Hop) -> io::Result<()> {
    let fd = socket()?;
    let message = message(kind, destination, hop);
    // The kernel applies the change inside this write and returns its errno from it.
    // SAFETY: `message` is readable for its whole length.
    let written = unsafe { libc::write(fd.as_raw_fd(), message.as_ptr().cast(), message.len()) };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn is_host(network: IpNetwork) -> bool {
    network.prefix() == if network.is_ipv4() { 32 } else { 128 }
}

fn message(kind: libc::c_int, destination: IpNetwork, hop: Hop) -> Vec<u8> {
    let host = is_host(destination);
    let mut flags = libc::RTF_UP | libc::RTF_STATIC;
    let mut addrs = libc::RTA_DST | libc::RTA_GATEWAY;

    let mut body = sockaddr(destination.network());
    match hop {
        Hop::Gateway(gateway) => {
            flags |= libc::RTF_GATEWAY;
            body.extend(sockaddr(gateway.0));
        }
        Hop::Interface(index) => body.extend(link(index)),
    }
    if host {
        flags |= libc::RTF_HOST;
    } else {
        addrs |= libc::RTA_NETMASK;
        body.extend(sockaddr(destination.mask()));
    }

    // SAFETY: `rt_msghdr` is plain integers, for which all zeroes is a valid value.
    let mut header: libc::rt_msghdr = unsafe { std::mem::zeroed() };
    header.rtm_msglen = (HEADER + body.len()) as u16;
    header.rtm_version = libc::RTM_VERSION as u8;
    header.rtm_type = kind as u8;
    header.rtm_flags = flags;
    header.rtm_addrs = addrs;
    header.rtm_seq = 1;

    // SAFETY: reading an initialised plain-integer struct as bytes.
    let raw =
        unsafe { std::slice::from_raw_parts((&header as *const libc::rt_msghdr).cast(), HEADER) };
    let mut message: Vec<u8> = <[u8]>::to_vec(raw);
    message.extend(body);
    message
}

/// An address as the kernel lays it out: length, family, then the address at a fixed offset.
fn sockaddr(address: IpAddr) -> Vec<u8> {
    match address {
        IpAddr::V4(v4) => {
            let mut raw = vec![0u8; size_of::<libc::sockaddr_in>()];
            raw[0] = raw.len() as u8;
            raw[1] = libc::AF_INET as u8;
            raw[V4_ADDR..V4_ADDR + 4].copy_from_slice(&v4.octets());
            raw
        }
        IpAddr::V6(v6) => {
            let mut raw = vec![0u8; size_of::<libc::sockaddr_in6>()];
            raw[0] = raw.len() as u8;
            raw[1] = libc::AF_INET6 as u8;
            // A link-local next hop carries its interface inside the address (bytes 2 and 3), both
            // here and in what `parse` reads, so it survives the round trip without a scope id.
            raw[V6_ADDR..V6_ADDR + 16].copy_from_slice(&v6.octets());
            raw
        }
    }
}

fn link(index: u32) -> Vec<u8> {
    let mut raw = vec![0u8; size_of::<libc::sockaddr_dl>()];
    raw[0] = raw.len() as u8;
    raw[1] = libc::AF_LINK as u8;
    raw[2..4].copy_from_slice(&(index as u16).to_ne_bytes());
    raw
}

fn parse(mut raw: &[u8], family: IpFamily) -> Vec<Route> {
    let mut routes = Vec::new();
    while raw.len() >= HEADER {
        // SAFETY: at least `HEADER` readable bytes, read without assuming alignment into a struct
        // of plain integers.
        let header: libc::rt_msghdr = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast()) };
        let len = usize::from(header.rtm_msglen);
        if len < HEADER || len > raw.len() {
            break;
        }
        if let Some(route) = entry(&header, &raw[HEADER..len], family) {
            routes.push(route);
        }
        raw = &raw[len..];
    }
    routes
}

fn entry(header: &libc::rt_msghdr, mut body: &[u8], family: IpFamily) -> Option<Route> {
    let (mut destination, mut gateway, mut mask) = (None, None, None);
    for bit in 0..8 {
        let which = 1 << bit;
        if header.rtm_addrs & which == 0 || body.is_empty() {
            continue;
        }
        let len = usize::from(body[0]);
        let address = body.get(..len)?;
        match which {
            libc::RTA_DST => destination = Some(ip(address, family)),
            libc::RTA_NETMASK => mask = Some(ip(address, family)),
            // Only an IP next hop is a gateway; a directly reachable route names its link here.
            libc::RTA_GATEWAY
                if header.rtm_flags & libc::RTF_GATEWAY != 0
                    && matches!(address.get(1), Some(&af) if libc::c_int::from(af) == libc::AF_INET
                        || libc::c_int::from(af) == libc::AF_INET6) =>
            {
                gateway = Some(Gateway(ip(address, family)));
            }
            _ => {}
        }
        // Addresses are padded to four bytes, and an empty one still takes four.
        body = body.get(len.max(1).next_multiple_of(4)..).unwrap_or(&[]);
    }
    let destination = destination?;
    let host = header.rtm_flags & libc::RTF_HOST != 0;
    let prefix = match (host, mask) {
        (true, _) => {
            if destination.is_ipv4() {
                32
            } else {
                128
            }
        }
        (false, Some(mask)) => leading_ones(mask),
        // A default route may come with no mask at all.
        (false, None) => 0,
    };
    Some(Route {
        destination: IpNetwork::new(destination, prefix).ok()?,
        gateway,
        if_index: u32::from(header.rtm_index),
        scoped: header.rtm_flags & libc::RTF_IFSCOPE != 0,
        host,
        transient: header.rtm_flags & (libc::RTF_WASCLONED | libc::RTF_DYNAMIC) != 0,
    })
}

/// The address in a `sockaddr` whose trailing zero bytes the kernel may have cut off.
fn ip(raw: &[u8], family: IpFamily) -> IpAddr {
    fn padded<const N: usize>(raw: &[u8], from: usize) -> [u8; N] {
        let mut out = [0u8; N];
        let have = raw.get(from..).unwrap_or(&[]);
        let n = have.len().min(N);
        out[..n].copy_from_slice(&have[..n]);
        out
    }
    match family {
        IpFamily::V4 => IpAddr::V4(Ipv4Addr::from(padded::<4>(raw, V4_ADDR))),
        IpFamily::V6 => IpAddr::V6(Ipv6Addr::from(padded::<16>(raw, V6_ADDR))),
    }
}

fn leading_ones(mask: IpAddr) -> u8 {
    match mask {
        IpAddr::V4(v4) => u32::from(v4).leading_ones() as u8,
        IpAddr::V6(v6) => u128::from(v6).leading_ones() as u8,
    }
}

/// Wakes when the kernel reports any change to routes, addresses or links.
///
/// Only a signal: what changed is read from [`table`], so a lost or coalesced message costs
/// nothing.
pub(crate) struct Events(tokio::io::unix::AsyncFd<OwnedFd>);

impl Events {
    pub fn subscribe() -> io::Result<Self> {
        let fd = socket()?;
        // SAFETY: `fd` is a valid descriptor owned here.
        let set = unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK)
        };
        if set < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is an `OwnedFd` that was just opened, and moving it into the `AsyncFd`
        // gives it sole ownership: it stays open, and `as_raw_fd` keeps returning the same
        // descriptor, until the `AsyncFd` drops it.
        Ok(Self(unsafe { tokio::io::unix::AsyncFd::register(fd) }?))
    }

    /// Wait for a change, then swallow everything already queued behind it.
    pub async fn changed(&self) -> io::Result<()> {
        loop {
            let mut ready = self.0.readable().await?;
            if let Ok(result) = ready.try_io(|fd| drain(fd.get_ref())) {
                return result;
            }
        }
    }
}

/// Read until the queue is empty. `WouldBlock` only when there was nothing in it to begin with.
fn drain(fd: &OwnedFd) -> io::Result<()> {
    let mut seen = false;
    let mut buffer = [0u8; 4096];
    loop {
        // SAFETY: `buffer` is writable for its whole length.
        let size =
            unsafe { libc::recv(fd.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len(), 0) };
        if size > 0 {
            seen = true;
            continue;
        }
        if size == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock if seen => return Ok(()),
            // The kernel dropped messages nobody read in time: something did change.
            _ if error.raw_os_error() == Some(libc::ENOBUFS) => seen = true,
            _ => return Err(error),
        }
    }
}
