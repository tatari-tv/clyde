#![allow(clippy::unwrap_used)]

use super::*;
use tempfile::TempDir;

const SID: &str = "abcd1111-7a3b-4a9c-93b1-6e2a90d1f042";

fn claude_dir_with(files: &[(&str, &str)]) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("sessions");
    fs::create_dir_all(&dir).unwrap();
    for (name, body) in files {
        fs::write(dir.join(name), body).unwrap();
    }
    tmp
}

/// A pid no process holds: above the kernel's pid_max on every platform this runs on.
const DEAD_PID: u32 = 4_194_000;

fn entry(pid: u32, sid: &str) -> String {
    format!(r#"{{"pid":{pid},"sessionId":"{sid}"}}"#)
}

#[test]
fn own_pid_naming_the_session_is_live() {
    let tmp = claude_dir_with(&[("1.json", &entry(std::process::id(), SID))]);
    assert!(matches!(check(tmp.path(), SID), LiveGuard::Refused(r) if r.contains("session is live")));
}

#[test]
fn dead_pid_is_clear() {
    let tmp = claude_dir_with(&[("1.json", &entry(DEAD_PID, SID))]);
    assert_eq!(check(tmp.path(), SID), LiveGuard::Clear);
}

#[test]
fn live_pid_for_another_session_is_clear() {
    let tmp = claude_dir_with(&[("1.json", &entry(std::process::id(), "other"))]);
    assert_eq!(check(tmp.path(), SID), LiveGuard::Clear);
}

#[test]
fn missing_registry_dir_refuses() {
    let tmp = TempDir::new().unwrap();
    assert!(matches!(check(tmp.path(), SID), LiveGuard::Refused(_)));
}

#[test]
fn unparseable_file_refuses_and_non_json_is_ignored() {
    let tmp = claude_dir_with(&[("1.json", "not json")]);
    assert!(matches!(check(tmp.path(), SID), LiveGuard::Refused(r) if r.contains("not parseable")));
    let tmp = claude_dir_with(&[("1.key", "not json")]);
    assert_eq!(check(tmp.path(), SID), LiveGuard::Clear);
}

#[test]
fn matching_file_without_a_usable_pid_refuses() {
    for body in [
        format!(r#"{{"sessionId":"{SID}"}}"#),
        format!(r#"{{"pid":0,"sessionId":"{SID}"}}"#),
    ] {
        let tmp = claude_dir_with(&[("1.json", &body)]);
        assert!(matches!(check(tmp.path(), SID), LiveGuard::Refused(r) if r.contains("no usable pid")));
    }
}

/// A FIFO named `*.json` in the registry is refused by path, without opening it.
///
/// BITES: drop the regular-file check in `check_file` and `fs::read` blocks on the FIFO, so the
/// deadline fires.
#[test]
fn fifo_registry_entry_refuses_without_blocking() {
    let tmp = claude_dir_with(&[]);
    let fifo = sessions_dir(tmp.path()).join("1.json");
    crate::relocate::tests::mkfifo(&fifo);
    let claude_dir = tmp.path().to_path_buf();
    let verdict = crate::relocate::tests::within_deadline(move || check(&claude_dir, SID));
    assert!(
        matches!(&verdict, LiveGuard::Refused(r) if r.contains("is not a regular file") && r.contains(&fifo.display().to_string())),
        "{verdict:?}"
    );
}
