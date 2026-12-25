//! Where a tunnel owner keeps its files on macOS.
//!
//! Only root can create a `utun`, so every owner is root and there is one place for all of them,
//! whoever ran `sudo`. macOS keeps `HOME` across `sudo`: without this the owner would leave
//! root-owned files in the user's own directory, and a second user could not see the first one's
//! rollback journal.
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// Configs, settings and the rollback journal.
const STATE_DIR: &str = "/var/db/floppa-vpn";
/// The ownership lock. Emptied at boot.
const RUN_DIR: &str = "/var/run/floppa-vpn";

pub(crate) fn state_dir() -> io::Result<PathBuf> {
    root_dir(Path::new(STATE_DIR))
}

pub(crate) fn run_dir() -> io::Result<PathBuf> {
    root_dir(Path::new(RUN_DIR))
}

/// Create the directory, or check that the one already there is root's alone.
fn root_dir(dir: &Path) -> io::Result<PathBuf> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must belong to root alone", dir.display()),
        ));
    }
    Ok(dir.to_path_buf())
}
