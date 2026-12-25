//! Installing the tunnel service on macOS.
//!
//! On Linux a package does this. Here the command-line client installs itself: it copies its own
//! binary to a place only root can write and has launchd keep it running. Afterwards nothing
//! needs `sudo` — whoever is in the `floppa` group drives the service over its socket.
//!
//! The service runs all the time instead of being started by its socket. That is what lets it
//! bring the last connection back at boot with nobody asking, so there is no second job for that.

use anyhow::{Context, Result, bail};
use floppa_vpn_core::client_mode::{ServiceAccess, probe, system_socket};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// The launchd label, and the name of the installed binary.
pub const LABEL: &str = "dev.okhsunrog.floppa-vpn";
/// Members may drive the tunnel.
pub const GROUP: &str = "floppa";
const TOOLS_DIR: &str = "/Library/PrivilegedHelperTools";
const PLIST: &str = "/Library/LaunchDaemons/dev.okhsunrog.floppa-vpn.plist";
pub const LOG_DIR: &str = "/var/log/floppa-vpn";
/// The `admin` group, the same number on every Mac.
const ADMIN_GID: u32 = 80;
/// How long the service may take to put the network back. launchd kills it after this.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn install() -> Result<()> {
    require_root("install")?;
    let binary = Path::new(TOOLS_DIR).join(LABEL);

    ensure_group()?;
    // Read before anything is replaced: this may be the installed copy, reinstalling itself.
    let program = std::fs::read(std::env::current_exe()?).context("reading this program")?;
    ensure_tools_dir()?;
    ensure_log_dir()?;

    unload()?;
    place(&binary, &program, 0o755)?;
    place(Path::new(PLIST), plist(&binary).as_bytes(), 0o644)?;
    // A service somebody disabled earlier would otherwise be refused without a reason.
    launchctl(&["enable", &target()])?;
    launchctl(&["bootstrap", "system", PLIST])?;
    wait_until_it_answers().await?;

    eprintln!("The tunnel service is installed and running.");
    match std::env::var("SUDO_USER").ok().filter(|u| u != "root") {
        Some(user) => {
            run(
                "/usr/sbin/dseditgroup",
                &["-o", "edit", "-a", &user, "-t", "user", GROUP],
            )?;
            eprintln!("{user} may now use it without sudo: `floppa connect`, `floppa status`.");
        }
        None => eprintln!(
            "Nobody may use it yet. Add a person with \
             `sudo dseditgroup -o edit -a <user> -t user {GROUP}`."
        ),
    }
    Ok(())
}

pub fn uninstall() -> Result<()> {
    require_root("uninstall")?;
    unload()?;
    for path in [
        Path::new(PLIST),
        &Path::new(TOOLS_DIR).join(LABEL),
        &system_socket(),
    ] {
        remove(path)?;
    }
    if group_exists() {
        run("/usr/sbin/dseditgroup", &["-o", "delete", GROUP])?;
    }
    eprintln!(
        "The tunnel service is removed. Its configs and settings are still in {}, and its logs in \
         {LOG_DIR}.",
        floppa_vpn_core::rpc::SYSTEM_STATE_DIR
    );
    Ok(())
}

/// The id of [`GROUP`], if the service was ever installed.
pub fn group_id() -> Option<u32> {
    let name = std::ffi::CString::new(GROUP).ok()?;
    let mut buffer = vec![0u8; 16 * 1024];
    // SAFETY: `group` is pointers and integers, for which all zeroes is a valid value.
    let mut entry: libc::group = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local, and the buffer length is the buffer's own.
    let code = unsafe {
        libc::getgrnam_r(
            name.as_ptr(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        )
    };
    (code == 0 && !found.is_null()).then_some(entry.gr_gid)
}

/// Where the service writes its log. Administrators may read it.
pub fn ensure_log_dir() -> Result<()> {
    std::fs::create_dir_all(LOG_DIR).with_context(|| format!("creating {LOG_DIR}"))?;
    std::os::unix::fs::chown(LOG_DIR, Some(0), Some(ADMIN_GID))?;
    std::fs::set_permissions(LOG_DIR, std::fs::Permissions::from_mode(0o750))?;
    Ok(())
}

fn require_root(action: &str) -> Result<()> {
    if !crate::service::is_root() {
        bail!("run it as an administrator: `sudo floppa service {action}`");
    }
    Ok(())
}

fn target() -> String {
    format!("system/{LABEL}")
}

fn group_exists() -> bool {
    group_id().is_some()
}

fn ensure_group() -> Result<()> {
    if group_exists() {
        return Ok(());
    }
    run(
        "/usr/sbin/dseditgroup",
        &["-o", "create", "-r", "Floppa VPN", GROUP],
    )
}

/// launchd runs what is in here as root, so nobody else may be able to change it.
fn ensure_tools_dir() -> Result<()> {
    std::fs::create_dir_all(TOOLS_DIR).with_context(|| format!("creating {TOOLS_DIR}"))?;
    let meta = std::fs::symlink_metadata(TOOLS_DIR)?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        bail!("{TOOLS_DIR} can be changed by other users; refusing to run a service from it");
    }
    Ok(())
}

/// Put a root-owned file in place in one step.
///
/// A new file and a rename, never a write over the old one: macOS checks a program's signature
/// against the file it started from, and kills it when that file changes underneath. Writing the
/// contents also leaves behind the quarantine mark a downloaded binary carries.
fn place(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = Path::new(&new);
    remove(new)?;
    std::fs::write(new, contents)
        .and_then(|()| std::os::unix::fs::chown(new, Some(0), Some(0)))
        .and_then(|()| std::fs::set_permissions(new, std::fs::Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(new, path))
        .with_context(|| format!("writing {}", path.display()))
}

fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn plist(binary: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>service</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>ExitTimeOut</key>
    <integer>{exit}</integer>
    <key>StandardErrorPath</key>
    <string>{LOG_DIR}/stderr.log</string>
</dict>
</plist>
"#,
        binary = binary.display(),
        exit = EXIT_TIMEOUT.as_secs(),
    )
}

fn loaded() -> bool {
    Command::new("/bin/launchctl")
        .args(["print", &target()])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Stop the service and wait until it is gone. It takes the tunnel down on its way out, and
/// loading a new one before that is refused.
fn unload() -> Result<()> {
    if !loaded() {
        return Ok(());
    }
    // It reports an error when the service needs time to stop, so only the outcome counts.
    let asked = launchctl(&["bootout", &target()]);
    let deadline = Instant::now() + EXIT_TIMEOUT + Duration::from_secs(5);
    while loaded() {
        if Instant::now() >= deadline {
            return Err(asked
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("the running service did not stop")));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

async fn wait_until_it_answers() -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let access = probe(&system_socket()).await;
        if access == ServiceAccess::Available {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("the service was installed but does not answer ({access:?}); see {LOG_DIR}");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn launchctl(args: &[&str]) -> Result<()> {
    run("/bin/launchctl", args)
}

fn run(program: &str, args: &[&str]) -> Result<()> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed ({}): {}{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}
