//! The reindex side of the per-session lock, in its own test binary on purpose.
//!
//! A `flock` lives on the open file description, and a thread that forks a child (`git`) duplicates
//! every open descriptor until the child execs. In the lib's unit-test binary, sibling tests fork
//! `git` constantly, so a lock this test just released could stay held for a moment and the next
//! reindex would skip the session (measured: 2 of 40 parallel `index::tests` runs). Here nothing else
//! runs in the process, and every child `reindex` forks has exited before it returns, so "released"
//! means released.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use sessions::Db;

const UUID_A: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";
const UUID_B: &str = "1a2b3c4d-0000-4000-8000-000000000001";

fn user_message(cwd: &Path, session_id: &str, timestamp: &str) -> String {
    serde_json::json!({
        "type": "user", "cwd": cwd.to_string_lossy(), "timestamp": timestamp,
        "sessionId": session_id, "message": {"content": "hello"},
    })
    .to_string()
}

fn write(path: &Path, lines: &[String]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.join("\n")).unwrap();
}

/// A session whose per-session lock a move holds is neither parsed nor written this pass, and the
/// other sessions still index. Once the lock is free, the next pass picks it up.
///
/// BITES: drop the `try_lock` in `reindex` and the locked session's row takes the new transcript.
#[test]
fn reindex_skips_a_session_whose_move_lock_is_held() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let cwd = tmp.path().join("work");
    let locked_path = projects.join("-work-a").join(format!("{UUID_A}.jsonl"));
    let free_path = projects.join("-work-b").join(format!("{UUID_B}.jsonl"));
    write(&locked_path, &[user_message(&cwd, UUID_A, "2026-06-21T10:00:00Z")]);
    write(&free_path, &[user_message(&cwd, UUID_B, "2026-06-21T10:00:00Z")]);
    let db_path = tmp.path().join("sessions.db");
    let db = Db::open_at(&db_path).unwrap();
    let roots = vec![tmp.path().join("repos")];
    sessions::reindex(&db, &projects, &roots).unwrap();
    let locked_before = db.get(UUID_A).unwrap().unwrap();
    let free_before = db.get(UUID_B).unwrap().unwrap();

    // Both transcripts grow; the move holds UUID_A's lock.
    for (path, id) in [(&locked_path, UUID_A), (&free_path, UUID_B)] {
        write(
            path,
            &[
                user_message(&cwd, id, "2026-06-21T10:00:00Z"),
                user_message(&cwd, id, "2026-06-21T11:00:00Z"),
            ],
        );
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
    }
    let held = sessions::lock::lock_for_move(&db_path, UUID_A).unwrap();

    let stats = sessions::reindex(&db, &projects, &roots).unwrap();
    assert_eq!(stats.skipped_locked, 1, "{stats:?}");
    assert_eq!(stats.scanned, 2, "a locked session is still scanned: {stats:?}");
    assert_eq!(stats.upserted, 1, "the unlocked session still indexes: {stats:?}");
    assert_eq!(
        db.get(UUID_A).unwrap().unwrap(),
        locked_before,
        "the locked row is untouched"
    );
    assert_ne!(db.get(UUID_B).unwrap().unwrap().n_msgs, free_before.n_msgs);

    drop(held);
    let stats = sessions::reindex(&db, &projects, &roots).unwrap();
    assert_eq!(stats.skipped_locked, 0, "{stats:?}");
    assert_ne!(db.get(UUID_A).unwrap().unwrap().n_msgs, locked_before.n_msgs);
}
