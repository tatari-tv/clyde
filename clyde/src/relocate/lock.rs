//! Serialize moves of one session: an exclusive, non-blocking `flock` on
//! `<db dir>/move-locks/<id>.lock`, held from preflight through verify.
//!
//! Without it two moves of the same id can interleave (A -> B finishes, B -> A runs, then the
//! first move's verify mistakes the second move's row for a reindex revert and re-applies over
//! it). The lock file is never removed: unlinking a flocked path lets a third process lock a fresh
//! inode while the second still holds the old one.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use eyre::{Context, Result, bail};

/// The lock dir, beside the catalog.
const LOCK_DIR: &str = "move-locks";

/// Held for the life of the value; the kernel drops the lock when the file closes.
#[derive(Debug)]
pub(crate) struct MoveLock {
    _file: File,
}

/// `<db dir>/move-locks/<id>.lock`.
pub(crate) fn lock_path(db_path: &Path, session_id: &str) -> Result<PathBuf> {
    if session_id.is_empty() || session_id == "." || session_id == ".." || session_id.contains(['/', '\0']) {
        bail!("invalid session id for a move lock: {session_id:?}");
    }
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(dir.join(LOCK_DIR).join(format!("{session_id}.lock")))
}

/// Take the move lock for `session_id`, or refuse when another move holds it.
pub(crate) fn acquire(db_path: &Path, session_id: &str) -> Result<MoveLock> {
    let path = lock_path(db_path, session_id)?;
    log::debug!("lock::acquire: path={}", path.display());
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open the move lock {}", path.display()))?;
    // SAFETY: the fd is owned by `file`, open for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            bail!("another move of {session_id} is running");
        }
        return Err(err).with_context(|| format!("failed to lock {}", path.display()));
    }
    Ok(MoveLock { _file: file })
}
