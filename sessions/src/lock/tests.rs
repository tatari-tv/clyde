#![allow(clippy::unwrap_used)]

use super::*;

const SID: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";

/// One catalog reached through a symlinked dir and a symlinked file: every alias maps to one lock
/// file, existing catalog or not, and a lock taken through one alias blocks the others.
///
/// BITES: key the lock dir off the raw `db_path` parent and the aliases get separate lock files,
/// so both locks succeed.
#[test]
fn aliases_of_one_catalog_share_one_lock() {
    let tmp = tempfile::TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let real_db = real.join("sessions.db");
    fs::write(&real_db, b"").unwrap();
    let alias_dir = tmp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias_dir).unwrap();
    let alias_db = alias_dir.join("sessions.db");
    let linked_db = tmp.path().join("linked.db");
    std::os::unix::fs::symlink(&real_db, &linked_db).unwrap();

    let want = lock_path(&real_db, SID).unwrap();
    assert_eq!(lock_path(&alias_db, SID).unwrap(), want);
    assert_eq!(lock_path(&linked_db, SID).unwrap(), want);
    // A catalog not created yet resolves through its canonical parent.
    assert_eq!(
        lock_path(&alias_dir.join("new.db"), SID).unwrap(),
        lock_path(&real.join("new.db"), SID).unwrap()
    );

    let held = lock_for_move(&alias_db, SID).unwrap();
    assert!(
        try_lock(&real_db, SID).unwrap().is_none(),
        "the real path must see the alias's lock"
    );
    assert!(try_lock(&linked_db, SID).unwrap().is_none(), "the file symlink too");
    drop(held);
    assert!(try_lock(&real_db, SID).unwrap().is_some());
}

/// `Db::path` is the canonical catalog path, the one the lock keys on, whatever alias opened it.
#[test]
fn db_path_is_canonical() {
    let tmp = tempfile::TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let alias_dir = tmp.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias_dir).unwrap();
    let db = crate::Db::open_at(&alias_dir.join("sessions.db")).unwrap();
    assert_eq!(db.path().unwrap(), fs::canonicalize(real.join("sessions.db")).unwrap());
}
