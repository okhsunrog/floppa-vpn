//! Which of the three ways of running a tunnel this client is in.
//!
//! A machine can hold the tunnel in one of three places, and a client has to pick one before it
//! does anything: the **system service**, an **unprivileged actor in this process** that raises
//! polkit for each change it makes, or an actor in this process that is **already root**. The
//! first is the one to prefer where it exists; the other two are what every other platform has,
//! and what a native package or a local build has on Linux.
//!
//! # Decided once
//!
//! Whatever this answers, the caller keeps for its whole run. Not because re-checking is
//! expensive, but because the two modes must not both be live: a second actor would take the
//! interface the first is using and lay its own routes and DNS over them, holding a rollback
//! journal that knows nothing about what the other applied. Deciding once is what makes "one
//! actor owns the machine's network" a property rather than a hope. (The privileged helper
//! refuses the overlap too, as a floor under this — see `ensure-tun`.)
//!
//! # Being refused is not the same as finding nothing
//!
//! The distinction this module exists for. A socket that will not open because the user is not in
//! the group is a *service that is there*, and falling back to the in-process path would work —
//! polkit would ask for a password and the tunnel would come up — which is precisely the problem:
//! it would work slightly worse, forever, for a reason nobody would ever be shown. Every connect
//! would raise a prompt, the tunnel would still die with the program, and the answer ("you are not
//! in the `floppa` group") would never be said out loud.

use crate::rpc::{PROTOCOL_VERSION, STATE_POLL_DEADLINE, VpnRpcClient};
use std::path::Path;
use std::time::Duration;
use tokio_util::codec::length_delimited::LengthDelimitedCodec;
use tracing::debug;

/// How long to wait for a service to say what it is.
///
/// It looks generous for a call over a local socket, and it is not. Under socket activation the
/// connection succeeds *immediately* — the kernel queues it against a socket systemd is holding —
/// and only then does systemd fork and exec the service, which has to read its config store off
/// disk and start an actor before it can answer anything. So this is not the latency of a call, it
/// is the latency of a cold start, and shrinking it to what a warm service needs would make a
/// first connect report "no service" on a slow machine.
pub(crate) const PROBE_DEADLINE: Duration = Duration::from_secs(5);

#[cfg(not(target_os = "macos"))]
const ADD_TO_GROUP: &str = "sudo usermod -aG floppa $USER";
#[cfg(target_os = "macos")]
const ADD_TO_GROUP: &str = "sudo dseditgroup -o edit -a $USER -t user floppa";

#[cfg(not(target_os = "macos"))]
const RESTART: &str = "systemctl restart floppa-vpn.service";
/// Installing again is also how an updated client replaces the copy the service runs from.
#[cfg(target_os = "macos")]
const RESTART: &str = "sudo floppa service install";

#[cfg(not(target_os = "macos"))]
const CHECK: &str = "`systemctl status floppa-vpn.service`";
#[cfg(target_os = "macos")]
const CHECK: &str = "the logs in /var/log/floppa-vpn";

/// What was found at the socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceAccess {
    /// A service is there, speaking this build's protocol. Drive it.
    Available,
    /// Nothing is listening. Run the tunnel in this process.
    ///
    /// Covers both "no socket file" and "a socket file left behind by a process that is gone",
    /// which is why this is decided by connecting rather than by looking: a stale socket refuses
    /// connections while still very much existing.
    Absent,
    /// A service is there and this user may not talk to it.
    Forbidden { detail: String },
    /// A service is there and speaks a protocol this build does not.
    ///
    /// Almost always an upgrade that replaced the binaries while the old service kept running.
    /// Distinct from [`Absent`](Self::Absent) because the answer is "restart the service", and
    /// quietly running a second actor beside a live one is the one thing that must not happen.
    WrongVersion { theirs: u32 },
    /// A socket exists but its service cannot be identified or reached reliably.
    Unresponsive { detail: String },
}

impl ServiceAccess {
    /// What to tell a person who cannot be served, in their terms rather than the socket's.
    ///
    /// `None` for the two answers that are not a problem.
    pub fn explain(&self) -> Option<String> {
        match self {
            Self::Available | Self::Absent => None,
            Self::Forbidden { detail } => Some(format!(
                "the tunnel service is running, but this user may not use it ({detail}).\n\
                 Only members of the `floppa` group may. If you are not one, an administrator can \
                 add you with `{ADD_TO_GROUP}`. If you were added recently, this \
                 login session started before that and does not have the group yet: log out and \
                 back in (or reboot). `id -nG` lists the groups this session has."
            )),
            Self::WrongVersion { theirs } => Some(format!(
                "the tunnel service speaks protocol {theirs} and this build speaks \
                 {PROTOCOL_VERSION} — it is still running the binary from before an update.\n\
                 Restart it with `{RESTART}`."
            )),
            Self::Unresponsive { detail } => Some(format!(
                "the tunnel service cannot be used ({detail}).\n\
                 Check {CHECK} and restart it if necessary with `{RESTART}`."
            )),
        }
    }
}

/// The socket the system service listens on.
///
/// Only where there is a service. Android compiles the rest of this module — its UI probes a socket
/// too — but reaches `:vpn` at a path the app resolves, not a system one, so the names this needs
/// are spelled out here rather than imported and left unused there.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn system_socket() -> std::path::PathBuf {
    Path::new(crate::rpc::SYSTEM_SOCKET_DIR).join(crate::rpc::SOCKET_NAME)
}

/// Nothing to start: systemd does it when the remote connects, and launchd keeps it running.
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct StartedByConnecting;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[async_trait::async_trait]
impl crate::remote::TunnelProcess for StartedByConnecting {
    async fn ensure_running(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The shared RPC client used by desktop GUI and CLI after selecting service mode.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn system_remote(spawn: &crate::actor::Spawn) -> std::sync::Arc<crate::remote::RemoteActor> {
    let socket = system_socket();
    crate::remote::RemoteActor::new(
        socket.parent().expect("the system socket has a directory"),
        std::sync::Arc::new(StartedByConnecting),
        spawn,
    )
}

/// Whether the socket opens at all, without waiting to be spoken to.
///
/// Instant: a connect to a Unix socket either succeeds, finds nothing, or is refused, and none of
/// those waits on the peer. [`ServiceAccess::WrongVersion`] is therefore never returned — nothing
/// has been said yet.
///
/// For a caller that cannot afford [`probe`]'s wait. The wait is not the call's latency but the
/// *service's cold start*: under socket activation the connection is accepted immediately, by
/// systemd, and only then is the service executed. A program with a window on screen must not
/// freeze for that, and does not have to: a mismatched version is already handled where it
/// matters, by the mirror declining to adopt a state it cannot read, so the only thing lost here
/// is learning about it a second earlier.
pub async fn reach(socket_path: &Path) -> ServiceAccess {
    match tokio::net::UnixStream::connect(socket_path).await {
        Ok(_) => ServiceAccess::Available,
        Err(e) => from_connect_error(socket_path, e),
    }
}

/// Ask the socket what is behind it.
///
/// Connects and makes one call, rather than stopping at the connection: a socket can be accepted
/// by something that then cannot talk to us, and the version is on the first answer anyway. Use
/// [`reach`] instead where waiting for a cold start would be felt.
pub async fn probe(socket_path: &Path) -> ServiceAccess {
    let stream = match tokio::net::UnixStream::connect(socket_path).await {
        Ok(stream) => stream,
        Err(e) => return from_connect_error(socket_path, e),
    };

    let framed = LengthDelimitedCodec::builder().new_framed(stream);
    let transport = tarpc::serde_transport::new(framed, tokio_serde::formats::Json::default());
    let client = VpnRpcClient::new(tarpc::client::Config::default(), transport).spawn();

    let mut ctx = tarpc::context::current();
    ctx.deadline = std::time::Instant::now() + PROBE_DEADLINE;
    // `state_since(0, 0)` is answered immediately whatever the actor is doing: nought is no run
    // the service can be having, so it never waits on the hold.
    let published = match tokio::time::timeout(
        PROBE_DEADLINE.min(STATE_POLL_DEADLINE),
        client.state_since(ctx, 0, 0),
    )
    .await
    {
        Ok(Ok(published)) => published,
        // A listening socket is evidence of another owner, even if it cannot answer.
        // Do not authorize an in-process fallback in this case.
        Ok(Err(e)) => {
            debug!("the socket answered but the call failed: {e}");
            return ServiceAccess::Unresponsive {
                detail: e.to_string(),
            };
        }
        Err(_) => {
            debug!("the socket accepted the connection and then said nothing");
            return ServiceAccess::Unresponsive {
                detail: "the service did not answer in time".into(),
            };
        }
    };

    if published.protocol == PROTOCOL_VERSION {
        ServiceAccess::Available
    } else {
        ServiceAccess::WrongVersion {
            theirs: published.protocol,
        }
    }
}

/// Read a failed connect for what it says about *why*. Also how [`RemoteActor`]'s calls classify
/// a refused connection, so the probe at startup and every later call agree.
///
/// [`RemoteActor`]: crate::remote::RemoteActor
pub(crate) fn from_connect_error(socket_path: &Path, e: std::io::Error) -> ServiceAccess {
    use std::io::ErrorKind;

    match e.kind() {
        // The one that must not be mistaken for absence.
        ErrorKind::PermissionDenied => ServiceAccess::Forbidden {
            detail: e.to_string(),
        },
        // No file, or a file nothing is listening on any more.
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            debug!("no service at {}: {e}", socket_path.display());
            ServiceAccess::Absent
        }
        // An unexpected failure does not prove that no service owns the network.
        _ => {
            debug!("nothing usable at {}: {e}", socket_path.display());
            ServiceAccess::Unresponsive {
                detail: e.to_string(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_path_with_nothing_at_it_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            probe(&dir.path().join("vpn.sock")).await,
            ServiceAccess::Absent
        );
    }

    /// The case a bare `Path::exists()` gets wrong: a process that died leaves its socket file
    /// behind, and the file is still there long after anything is listening.
    #[tokio::test]
    async fn a_socket_file_left_behind_by_a_dead_process_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vpn.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        drop(listener);

        assert!(path.exists(), "the file outlives the listener");
        assert_eq!(probe(&path).await, ServiceAccess::Absent);
    }

    #[tokio::test]
    async fn packaged_directory_allows_missing_socket_detection_but_not_service_access() {
        use std::os::unix::fs::PermissionsExt;

        let rule = include_str!("../../floppa/resources/tmpfiles.d/floppa-vpn.conf")
            .lines()
            .find(|line| line.starts_with("d /run/floppa-vpn "))
            .unwrap();
        let mode = u32::from_str_radix(rule.split_whitespace().nth(2).unwrap(), 8).unwrap();
        assert_ne!(
            mode & 0o001,
            0,
            "non-members must be able to traverse the directory"
        );
        assert_eq!(mode & 0o022, 0, "clients must not replace the socket");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vpn.sock");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(reach(&path).await, ServiceAccess::Absent);
        assert_eq!(probe(&path).await, ServiceAccess::Absent);

        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(matches!(
                reach(&path).await,
                ServiceAccess::Forbidden { .. }
            ));
            assert!(matches!(
                probe(&path).await,
                ServiceAccess::Forbidden { .. }
            ));
        }
    }

    /// Something is listening but never answers. A client must not hang on it, and must not
    /// mistake it for a service it can drive.
    #[tokio::test]
    async fn a_listener_that_never_answers_does_not_allow_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vpn.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            // Accept and hold, saying nothing.
            let _held = listener.accept().await;
            std::future::pending::<()>().await;
        });

        assert!(matches!(
            probe(&path).await,
            ServiceAccess::Unresponsive { .. }
        ));
    }

    /// The whole point of the module. A directory nobody may enter is how the socket is kept from
    /// the wrong users, and what comes back must say so rather than "there is nothing here".
    #[tokio::test]
    async fn a_socket_this_user_may_not_open_is_refused_not_missing() {
        use std::os::unix::fs::PermissionsExt;

        if unsafe { libc::geteuid() } == 0 {
            // Root is refused nothing, so there is nothing to observe.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let closed = dir.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        let path = closed.join("vpn.sock");
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();

        let access = probe(&path).await;
        // Restore before asserting, so a failure does not leave an undeletable temp directory.
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            matches!(access, ServiceAccess::Forbidden { .. }),
            "being refused must not read as nothing being there, got {access:?}"
        );
        assert!(
            access.explain().is_some_and(|s| s.contains("floppa")),
            "and it must say what to do about it"
        );
    }

    /// `reach` answers from the connection alone, so a listener that never speaks is *available*
    /// to it where `probe` calls it unresponsive. That difference is the point of having both: one asks
    /// "can I open this", the other "is there something I can talk to".
    #[tokio::test]
    async fn reaching_asks_only_whether_the_socket_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vpn.sock");

        assert_eq!(
            reach(&path).await,
            ServiceAccess::Absent,
            "nothing bound yet"
        );

        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let held = tokio::spawn(async move {
            let _accepted = listener.accept().await;
            std::future::pending::<()>().await;
        });
        assert_eq!(reach(&path).await, ServiceAccess::Available);
        held.abort();
    }

    /// The mapping on its own, by errno: what the kernel says when a `root:floppa 0660` socket
    /// is opened by a session without the group (`EACCES`), when there is no socket (`ENOENT`),
    /// and when a socket file is left with nothing listening (`ECONNREFUSED`).
    #[test]
    fn permission_denied_is_forbidden_and_missing_or_refused_connections_are_absent() {
        let path = Path::new("/run/floppa-vpn/vpn.sock");
        let read = |errno| from_connect_error(path, std::io::Error::from_raw_os_error(errno));
        assert!(matches!(
            read(libc::EACCES),
            ServiceAccess::Forbidden { .. }
        ));
        assert!(matches!(read(libc::EPERM), ServiceAccess::Forbidden { .. }));
        assert_eq!(read(libc::ENOENT), ServiceAccess::Absent);
        assert_eq!(read(libc::ECONNREFUSED), ServiceAccess::Absent);
        assert!(matches!(
            read(libc::EIO),
            ServiceAccess::Unresponsive { .. }
        ));
    }

    /// What a person is told names the group and the stale-session cause, because "add yourself
    /// to the group" is wrong advice to someone already in it whose session predates that.
    #[test]
    fn a_refusal_explains_the_group_and_the_login_session() {
        let text = ServiceAccess::Forbidden {
            detail: "Permission denied (os error 13)".into(),
        }
        .explain()
        .unwrap();
        assert!(text.contains("`floppa` group"), "{text}");
        assert!(text.contains("log out and back in"), "{text}");
    }

    #[test]
    fn the_answers_that_are_not_problems_have_nothing_to_explain() {
        assert!(ServiceAccess::Available.explain().is_none());
        assert!(ServiceAccess::Absent.explain().is_none());
        assert!(
            ServiceAccess::WrongVersion { theirs: 1 }
                .explain()
                .is_some_and(|s| s.contains("restart") || s.contains("Restart"))
        );
    }
}
