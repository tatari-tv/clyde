//! The live-session guard: refuse to move a session a running Claude Code process has open.
//!
//! Claude Code registers each running process as `<claude-dir>/sessions/<pid>.json` carrying the
//! `sessionId` it has open. A file naming this session whose pid answers `kill(pid, 0)` (success, or
//! `EPERM`, which means the process exists but belongs to someone else) means the session is live.
//! Every doubt refuses: a missing registry dir, a non-regular `.json` entry (never opened, since a
//! FIFO would block the read), an unreadable or unparseable file, a matching file
//! with no usable pid. A stale file left by a dead pid with a reused number also refuses; the
//! refusal names the file so the operator can delete it.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// The registry dir under `<claude-dir>`.
const SESSIONS_DIR: &str = "sessions";

/// The verdict of one guard pass.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LiveGuard {
    /// No registry entry names this session as running.
    Clear,
    /// The move must not happen; the text is the operator-facing reason.
    Refused(String),
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    pid: Option<i64>,
}

/// `<claude-dir>/sessions`.
pub(crate) fn sessions_dir(claude_dir: &Path) -> PathBuf {
    claude_dir.join(SESSIONS_DIR)
}

/// Scan `<claude-dir>/sessions/*.json` for `session_id`.
pub(crate) fn check(claude_dir: &Path, session_id: &str) -> LiveGuard {
    let dir = sessions_dir(claude_dir);
    log::debug!("live::check: dir={} session_id={session_id}", dir.display());
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            return LiveGuard::Refused(format!(
                "cannot check for a running session: {} is not readable ({e})",
                dir.display()
            ));
        }
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                return LiveGuard::Refused(format!("cannot list {}: {e}", dir.display()));
            }
        };
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        if let LiveGuard::Refused(reason) = check_file(&path, session_id) {
            return LiveGuard::Refused(reason);
        }
    }
    LiveGuard::Clear
}

fn check_file(path: &Path, session_id: &str) -> LiveGuard {
    // Before the read: `fs::read` on a FIFO blocks until a writer shows up.
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return LiveGuard::Refused(format!(
                "cannot check for a running session: {} is not a regular file",
                path.display()
            ));
        }
        Err(e) => {
            return LiveGuard::Refused(format!(
                "cannot check for a running session: {} is not readable ({e})",
                path.display()
            ));
        }
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            return LiveGuard::Refused(format!(
                "cannot check for a running session: {} is not readable ({e})",
                path.display()
            ));
        }
    };
    let entry: Entry = match serde_json::from_slice(&bytes) {
        Ok(entry) => entry,
        Err(e) => {
            return LiveGuard::Refused(format!(
                "cannot check for a running session: {} is not parseable ({e})",
                path.display()
            ));
        }
    };
    if entry.session_id.as_deref() != Some(session_id) {
        return LiveGuard::Clear;
    }
    let Some(pid) = entry.pid.and_then(|p| i32::try_from(p).ok()).filter(|p| *p > 0) else {
        return LiveGuard::Refused(format!(
            "{} names this session but carries no usable pid; delete it if the session is not running",
            path.display()
        ));
    };
    if process_exists(pid) {
        LiveGuard::Refused(format!(
            "session is live: pid {pid} ({}) has it open; close it first",
            path.display()
        ))
    } else {
        LiveGuard::Clear
    }
}

/// `kill(pid, 0)`: success or `EPERM` means a process with that pid exists. `pid` is > 0 here, so
/// this can never signal a process group.
fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 delivers nothing; it only asks the kernel whether `pid` can be signalled.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests;
