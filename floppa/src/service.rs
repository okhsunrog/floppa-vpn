//! The tunnel as a system service.
//!
//! The same binary, started a different way. What it holds is what the app used to hold in its own
//! process: the actor, the backends, the platform layer, the rollback journal and the config
//! store — and it keeps holding them when every client has gone away, which is the whole point.
//! Closing a window, or logging out, or never logging in at all, stops being something the tunnel
//! has an opinion about.
//!
//! It is a **system** service and not a per-user one, because a machine has one default route. Two
//! users cannot each have their own VPN in any sense that means anything, and pretending otherwise
//! would buy a second actor fighting the first for the same interface.
//!
//! CLI and GUI clients control this actor over RPC. The peer repair watcher runs
//! here too, using the server session supplied by a client.

use anyhow::{Context, Result, bail};
use std::sync::Arc;

use floppa_vpn_core::actor::deployment::Deployment;
use floppa_vpn_core::actor::handle::{IntentRequest, TunnelHandle};
use floppa_vpn_core::actor::{Spawn, TunnelActor};
use floppa_vpn_core::rollback::Journal;
use floppa_vpn_core::rpc::{SOCKET_NAME, SYSTEM_SOCKET_DIR, SYSTEM_STATE_DIR};
#[cfg(target_os = "linux")]
use floppa_vpn_core::rpc_listener;
use floppa_vpn_core::{create_backend, get_platform, rpc_server};

/// Hold the tunnel until the system asks for it back.
pub async fn run() -> Result<()> {
    // Before anything is created, so a mistaken invocation leaves no directories behind and no
    // half-initialised state. The check is `geteuid` rather than an attempt that fails somewhere
    // later: the failure would otherwise land in the middle of a connect, as a permission error on
    // a route, with nothing saying what the real problem was.
    if !is_root() {
        bail!(
            "`floppa service` configures the machine's routing and DNS and must run as root — \
             it is normally started by the system, not by hand"
        );
    }

    eprintln!("Mode: system service (tunnel owner)");
    let state_dir = std::path::Path::new(SYSTEM_STATE_DIR);
    create_private_dir(state_dir)?;
    floppa_vpn_core::diagnostics::init(state_dir, floppa_vpn_core::diagnostics::Role::Service);
    floppa_vpn_core::config::init_config_dir(state_dir.to_path_buf());
    // Both before the actor exists, because the store is the first thing it reads.
    #[cfg(target_os = "linux")]
    floppa_vpn_core::config::use_file_storage_only();

    let spawn: Spawn = Arc::new(|fut| {
        tokio::spawn(fut);
    });

    let handle = TunnelActor::spawn(
        create_backend(),
        Arc::new(get_platform()),
        // Durable across a crash. It matters more here than anywhere else: a service that is
        // killed mid-connect is restarted by systemd within seconds, and without the journal the
        // machine would be left holding routes to a tunnel that no longer exists while the next
        // run built another one beside them.
        Some(Journal::new(Journal::default_path(state_dir))),
        spawn.clone(),
        // `Persisted`, unlike a one-shot `floppa connect`: this process is what a machine has
        // instead of a logged-in user, so what it is told to keep, it keeps.
        Deployment {
            system_service: true,
            ..Deployment::default()
        },
    )
    .await
    .map_err(anyhow::Error::msg)?;

    floppa_provision::watcher::watch(handle.clone(), spawn.clone(), env!("CARGO_PKG_VERSION"));

    let server = start_server(handle.clone())?;

    let signal = wait_for_shutdown().await?;
    tracing::info!("{signal}; taking the tunnel down");

    // Stop accepting before unwinding: a client that connected during the teardown would be told
    // about a tunnel that is on its way out, and could raise an intent against an actor that is
    // about to stop answering.
    // A socket systemd made is left where it is; one bound here goes with its owner.
    server.shutdown_and_unlink();
    take_down(&handle).await;
    Ok(())
}

/// Serve on systemd's socket if there is one, and bind for ourselves if not.
///
/// Both, because the unit file is not the only way this runs: it is also how the service is tried
/// out before anything is installed, and a mode that only works under systemd is a mode that
/// cannot be debugged.
#[cfg(target_os = "linux")]
fn start_server(handle: TunnelHandle) -> Result<rpc_server::RpcServerHandle> {
    let session: Option<Arc<dyn rpc_server::SessionSink>> = Some(Arc::new(StateDirSession));

    if let Some(listener) =
        rpc_listener::inherited_listener().context("reading the socket systemd passed")?
    {
        log_who_may_connect(&std::path::Path::new(SYSTEM_SOCKET_DIR).join(SOCKET_NAME));
        return Ok(rpc_server::serve_on_listener(listener, handle, session));
    }

    // Root only, both of them. Who *else* may drive the tunnel is a question the `.socket` unit
    // answers, with a group and a mode, and it answers it before the socket exists — which is the
    // point of letting systemd own it. This branch has no unit to read that from, so it opens the
    // door to nobody rather than guessing: a bare `create_dir_all` leaves `0755` after umask, and
    // a socket bound inside it is one any local user can connect to and steer the machine's
    // routing with.
    //
    // The directory carries it as well as the socket. A mode on the socket alone is applied after
    // `bind` returns, and there is a moment before that where it is already listening.
    let dir = std::path::Path::new(SYSTEM_SOCKET_DIR);
    create_private_dir(dir)?;
    let socket = dir.join(SOCKET_NAME);
    let server = rpc_server::serve(&socket.to_string_lossy(), handle, session)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    restrict_to_owner(&socket)?;
    Ok(server)
}

/// Bind the socket and open it to the `floppa` group.
///
/// launchd does not own the socket, because the service runs whether or not anyone connects. So
/// the order matters here: the socket is bound inside a directory nobody else can enter, given its
/// group and mode, and only then is the directory opened. Outsiders may enter it, so that being
/// refused by a running service does not look like there being none.
#[cfg(target_os = "macos")]
fn start_server(handle: TunnelHandle) -> Result<rpc_server::RpcServerHandle> {
    use std::os::unix::fs::PermissionsExt;

    let session: Option<Arc<dyn rpc_server::SessionSink>> = Some(Arc::new(StateDirSession));
    let dir = std::path::Path::new(SYSTEM_SOCKET_DIR);
    create_private_dir(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let socket = dir.join(SOCKET_NAME);
    let server = rpc_server::serve(&socket.to_string_lossy(), handle, session)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let Some(group) = crate::launchd::group_id() else {
        restrict_to_owner(&socket)?;
        tracing::warn!(
            "there is no `{}` group, so only root may use this service",
            crate::launchd::GROUP
        );
        return Ok(server);
    };
    std::os::unix::fs::chown(&socket, Some(0), Some(group))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    Ok(server)
}

/// Say in the journal who the socket admits.
///
/// A client refused by the socket's mode never reaches this process — the kernel turns it away at
/// `connect` — so the service cannot log the refusal itself. What it can do is leave the rule in
/// the journal next to its own start, so whoever reads `journalctl -u floppa-vpn` after a client
/// reported "permission denied" sees the cause: only the socket's group may connect, and a login
/// session keeps the groups it started with.
#[cfg(target_os = "linux")]
fn log_who_may_connect(socket: &std::path::Path) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    match std::fs::metadata(socket) {
        Ok(meta) => tracing::info!(
            socket = %socket.display(),
            gid = meta.gid(),
            mode = format_args!("{:o}", meta.permissions().mode() & 0o777),
            "serving on the socket systemd passed; only members of its group may connect, and a \
             login session started before its user joined the group is refused until they log in again"
        ),
        Err(e) => tracing::info!(
            socket = %socket.display(),
            error = %e,
            "serving on the socket systemd passed; could not read its owner and mode"
        ),
    }
}

/// The server session, kept in the state directory on a client's behalf.
///
/// This is the half of the arrangement the client cannot do for itself. The store is root-owned,
/// so an unprivileged program cannot write it; and it has to be readable at boot, before anyone
/// has logged in, which rules out anybody's keyring. The client has the credentials and no way to
/// keep them here; this process has the place and no way to obtain them.
///
/// It goes through `floppa-provision` rather than writing the file directly, so the shape and the
/// filename have exactly one definition — the same one the peer watcher in this process reads
/// back a moment later.
struct StateDirSession;

impl rpc_server::SessionSink for StateDirSession {
    fn store(&self, session: Option<String>) -> Result<(), String> {
        let dir = floppa_vpn_core::config::config_dir()?;
        let parsed = match session {
            Some(raw) => Some(
                serde_json::from_str::<floppa_provision::ServerSession>(&raw)
                    .map_err(|e| format!("the session is not one this build understands: {e}"))?,
            ),
            None => None,
        };
        floppa_provision::session::store(&dir, parsed)
    }
}

/// Make a path readable and writable by its owner and nobody else.
fn restrict_to_owner(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("could not restrict {}", path.display()))
}

/// Ask the actor to go down, and wait for it to actually be down.
///
/// Waited on rather than fired off, exactly as the app does on exit: the actor holds the record of
/// what was applied, so it is the only thing that can undo precisely that, and a process that
/// exited first would leave the machine holding it.
async fn take_down(handle: &TunnelHandle) {
    let _ = handle.set_intent(IntentRequest::Suspend).await;
    match tokio::time::timeout(std::time::Duration::from_secs(10), handle.await_quiescent()).await {
        Ok(()) => tracing::info!("the tunnel is down and the machine is back as it was"),
        // Said plainly rather than swallowed: what is left behind is a route or a resolv.conf, and
        // the journal is what the next start will use to find it.
        Err(_) => tracing::warn!(
            "timed out waiting for the tunnel to settle; the rollback journal holds what was applied"
        ),
    }
    match tokio::time::timeout(std::time::Duration::from_secs(5), handle.flush_configs()).await {
        Ok(()) => tracing::debug!("the config store is flushed"),
        Err(_) => tracing::warn!("timed out waiting for the config store to flush"),
    }
}

/// The signals a service is stopped by. `SIGHUP` is included because losing a terminal is a
/// perfectly ordinary way to end a run started by hand.
async fn wait_for_shutdown() -> Result<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    tokio::select! {
        r = tokio::signal::ctrl_c() => { r?; Ok("SIGINT received") }
        _ = terminate.recv() => Ok("SIGTERM received"),
        _ = hangup.recv() => Ok("SIGHUP received"),
    }
}

pub(crate) fn is_root() -> bool {
    // SAFETY: `geteuid` reads this process's own effective uid and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Create a directory only its owner may enter, or leave alone the one that is already there.
///
/// Left alone deliberately: under systemd this is `RuntimeDirectory=` or `StateDirectory=`, made
/// with whatever ownership the unit asked for, and reaching in to narrow it would undo the
/// packaging's own decision about who may reach the socket.
fn create_private_dir(dir: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    if dir.is_dir() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("could not create {}", dir.display()))
}
