//! The routing gate's probe record through the real sweep: a recorded conclusive negative refuses a
//! later git-origin work slug, an ordinary first index still confers work, and clearing the record
//! recovers a refused session. Own submodule to keep `tests.rs` under the line-count limit.

use super::*;

/// **AC1, and the whole point of this branch.** No sequence of reindexes may upgrade a recorded
/// `personal` decision to `work`.
///
/// The sequence, which is the shape no test in the tree had before Phase 1:
///
/// 1. The session ran in a repo with NO origin. A reindex probes, gets the CONCLUSIVE `NoOrigin`,
///    and records it. The gate classifies personal.
/// 2. Someone runs `git remote add origin git@github.com:tatari-tv/side-project.git`, or
///    `gh repo create tatari-tv/<x> --source=.`, which is an ordinary workflow.
/// 3. A later reindex probes the SAME cwd, resolves, and writes a work slug at rank 0.
///
/// On v0.22.0 step 3 flips the session to `work, would-send=True` and a personal transcript is
/// queued for the work Anthropic account. Reproduced end to end against the installed binary, and
/// again in the Phase 1 harness.
///
/// What refuses it is the RECORD of step 1, not a timestamp. clyde always looks after the session
/// ran, so time alone cannot separate this from an ordinary first index; only the earlier FAILED
/// observation can.
///
/// BITES: delete the `facts.repo_probe` branch from `session::scope`'s git-origin arm and this
/// enriches.
#[test]
fn scope_never_upgrades_personal_to_work_on_a_later_probe() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = Db::open_memory().unwrap();

    // An unanchored cwd, so the remote is the only thing that could place this session.
    let parent = write_transcript(tmp.path(), UUID_A, "my own side project");
    insert(&db, tmp.path(), UUID_A, "/Users/luke/Projects/side-project", &parent);

    // Step 1: the probe was conclusive, and the reindex recorded it.
    db.record_probe(
        UUID_A,
        None,
        &common::repo::ProbeOutcome::NoOrigin,
        dt("2026-07-01T00:00:00Z"),
    )
    .unwrap();

    // Steps 2 and 3: a remote now exists, and a later pass attributed a WORK slug from it.
    set_git_origin(&db, UUID_A, "tatari-tv/side-project");

    let fake = Fake::ok(&["x"]);
    let stats = enrich(&db, Some(&fake), &test_opts()).unwrap();

    assert_eq!(
        fake.calls(),
        0,
        "a personal transcript reached the work account: {stats:?}"
    );
    assert_eq!(stats.enriched, 0);
    assert_eq!(stats.skipped_personal, 1);
}

/// The constraint the fix must not break, and the reason the register's fix (a) was rejected. An
/// ordinary teammate's remote was there all along, so the FIRST index resolves and nothing is ever
/// stamped. Work scope is conferred, and the v0.22.0 coverage win is preserved intact.
///
/// A first-sight test (`repo_paths.first_seen <= activity_at`) would refuse this row, because
/// `first_seen` records when clyde first LOOKED and clyde always looks after the session ran. That
/// is 0% coverage again, which is the bug v0.22.0 fixed.
///
/// BITES: refuse a git-origin work slug unconditionally (rather than only when a negative precedes
/// it) and this session stops being enriched.
#[test]
fn an_ordinary_first_index_still_confers_work_scope() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = Db::open_memory().unwrap();

    let parent = write_transcript(tmp.path(), UUID_A, "the philo rollout");
    insert(&db, tmp.path(), UUID_A, "/Users/stephen/code/work/philo", &parent);
    // No probe is ever recorded: the origin resolved on the first look.
    set_git_origin(&db, UUID_A, "tatari-tv/philo");

    let fake = Fake::ok(&["philo"]);
    let stats = enrich(&db, Some(&fake), &test_opts()).unwrap();
    assert_eq!(stats.enriched, 1, "the v0.22.0 coverage win must survive: {stats:?}");
    assert_eq!(fake.calls(), 1);
}

/// A refusal must stay RECOVERABLE, which is what `--clear-probe --session <id>` is for. Narrow and
/// explicit: it clears the record for named sessions only, and the next pass re-stamps if the cwd
/// still declines conclusively.
///
/// BITES: make `clear_probe` a no-op and the row stays refused after the operator's repair.
#[test]
fn clearing_the_probe_record_recovers_a_refused_session() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = Db::open_memory().unwrap();

    let parent = write_transcript(tmp.path(), UUID_A, "actually a work session");
    insert(&db, tmp.path(), UUID_A, "/Users/stephen/code/work/philo", &parent);
    db.record_probe(
        UUID_A,
        None,
        &common::repo::ProbeOutcome::NoOrigin,
        dt("2026-07-01T00:00:00Z"),
    )
    .unwrap();
    set_git_origin(&db, UUID_A, "tatari-tv/philo");

    let refused = enrich(&db, Some(&Fake::ok(&["x"])), &test_opts()).unwrap();
    assert_eq!(refused.skipped_personal, 1, "refused while the record stands");

    db.clear_probe(&[UUID_A.to_string()]).unwrap();

    let fake = Fake::ok(&["philo"]);
    let recovered = enrich(&db, Some(&fake), &test_opts()).unwrap();
    assert_eq!(
        recovered.enriched, 1,
        "the row must be recoverable, not permanently locked out: {recovered:?}"
    );
    assert_eq!(fake.calls(), 1);
}
