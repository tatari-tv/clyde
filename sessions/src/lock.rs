//! The per-session lock that keeps `clyde session move` and the indexer apart: an exclusive,
//! non-blocking `flock` on `<db dir>/move-locks/<id>.lock`.
//!
//! The move holds it from before it reads the row until after verify. `reindex` takes it around
//! each session it re-parses and writes, and skips a session whose lock is held. So no reindex can
//! parse a move's prepared destination or write a row while the move is deciding what that row
//! says, and two moves of one session cannot interleave.
//!
//! The lock file is never removed: unlinking a flocked path lets a third process lock a fresh inode
//! while the second still holds the old one. One empty file per session ever locked is the cost.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use eyre::{Context, Result, bail};
use log::debug;

/// The lock dir, beside the catalog.
const LOCK_DIR: &str = "move-locks";

/// Held for the life of the value; the kernel drops the lock when the file closes.
#[derive(Debug)]
pub struct SessionLock {
    _file: File,
}

/// The catalog file's canonical path, so every alias of one catalog (a symlinked file or dir, a
/// relative `--db`) lands on the same lock dir: two aliases with two lock dirs would let two moves,
/// or a move and a reindex, both hold "the" lock. A catalog not created yet canonicalizes its
/// parent dir and keeps its file name.
pub fn canonical_db_path(db_path: &Path) -> Result<PathBuf> {
    if let Ok(path) = fs::canonicalize(db_path) {
        return Ok(path);
    }
    let name = db_path
        .file_name()
        .ok_or_else(|| eyre::eyre!("catalog path has no file name: {}", db_path.display()))?;
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).with_context(|| format!("failed to resolve {}", parent.display()))?;
    Ok(parent.join(name))
}

/// `<canonical db dir>/move-locks/<id>.lock`.
pub fn lock_path(db_path: &Path, session_id: &str) -> Result<PathBuf> {
    if session_id.is_empty() || session_id == "." || session_id == ".." || session_id.contains(['/', '\0']) {
        bail!("invalid session id for a session lock: {session_id:?}");
    }
    let db_path = canonical_db_path(db_path)?;
    let dir = db_path
        .parent()
        .ok_or_else(|| eyre::eyre!("catalog path has no parent dir: {}", db_path.display()))?;
    Ok(dir.join(LOCK_DIR).join(format!("{session_id}.lock")))
}

/// Take the lock for `session_id` without waiting: `None` when another process holds it.
pub fn try_lock(db_path: &Path, session_id: &str) -> Result<Option<SessionLock>> {
    let path = lock_path(db_path, session_id)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to open the session lock {}", path.display()))?;
    // SAFETY: the fd is owned by `file`, open for the duration of the call.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            debug!("lock::try_lock: held elsewhere path={}", path.display());
            return Ok(None);
        }
        return Err(err).with_context(|| format!("failed to lock {}", path.display()));
    }
    Ok(Some(SessionLock { _file: file }))
}

/// Take the move's lock for `session_id`, or refuse when a move or a reindex holds it.
pub fn lock_for_move(db_path: &Path, session_id: &str) -> Result<SessionLock> {
    debug!("lock::lock_for_move: session_id={session_id}");
    match try_lock(db_path, session_id)? {
        Some(lock) => Ok(lock),
        None => Err(eyre::eyre!("another move or a reindex of {session_id} is running")),
    }
}

/// Test-only: take the lock, waiting out a transient holder.
///
/// A lock released by one test thread can stay held for a moment after its `File` closes: a
/// sibling test thread that forks a child (`git`) in that window duplicates the descriptor, and the
/// open file description keeps the `flock` until the child execs (`O_CLOEXEC` closes it there).
/// Measured: 2 of 40 parallel `index::tests` runs hit it; the holder was gone by the time `/proc`
/// was scanned, and an immediate retry succeeded. A test asserting "the lock is free now" waits for
/// that window instead of failing on it.
#[cfg(test)]
pub(crate) fn lock_settled(db_path: &Path, session_id: &str) -> SessionLock {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(lock) = try_lock(db_path, session_id).unwrap_or(None) {
            return lock;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the session lock for {session_id} stayed held for 5s"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests;
