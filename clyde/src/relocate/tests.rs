#![allow(clippy::unwrap_used)]

use super::*;
use common::repo::ProbeOutcome;

const SOURCE: &str = "/p/-w-old/aaaa1111-0000-0000-0000-000000000000.jsonl";
const DEST: &str = "/p/-w-new/aaaa1111-0000-0000-0000-000000000000.jsonl";
const ELSEWHERE: &str = "/p/-w-third/aaaa1111-0000-0000-0000-000000000000.jsonl";

fn row() -> RelocateRow {
    RelocateRow {
        cwd: "/w/new".to_string(),
        project_dir: "/p/-w-new".to_string(),
        transcript_path: DEST.to_string(),
        facts: DestFacts {
            probe: ProbeOutcome::NotARepo,
            resolved: None,
            repo_probe: None,
            repo_host: None,
            repo_host_slug: None,
        },
    }
}

/// The catalog row as step 8 re-reads it: `cwd`, `project_dir`, `transcript_path` as given.
fn record(cwd: &str, project_dir: &str, transcript: &str) -> SessionRecord {
    SessionRecord {
        id: 1,
        session_id: "aaaa1111-0000-0000-0000-000000000000".to_string(),
        cwd: Some(cwd.to_string()),
        project_dir: project_dir.to_string(),
        transcript_path: PathBuf::from(transcript),
        title: None,
        first_prompt: None,
        summary: None,
        tags: vec![],
        tags_source: None,
        git_branch: None,
        repo: None,
        repo_source: None,
        model: None,
        n_msgs: 0,
        created: None,
        activity_at: None,
        modified: Timestamp::now(),
        cost: None,
        host: "testhost".to_string(),
        archived: false,
        staged_path: None,
    }
}

#[test]
fn verify_step_holds_when_the_row_says_what_the_commit_wrote() {
    let now = record("/w/new", "/p/-w-new", DEST);
    assert_eq!(verify_step(&now, &row(), SOURCE, None), VerifyStep::Holds);
}

/// A racing reindex wrote the old location back: the row still names this move's source, so it is
/// this move's to re-apply, against the value now stored.
#[test]
fn verify_step_reapplies_a_row_a_reindex_reverted() {
    let now = record("/w/old", "/p/-w-old", SOURCE);
    assert_eq!(
        verify_step(&now, &row(), SOURCE, None),
        VerifyStep::Reapply {
            expected: SOURCE.to_string()
        }
    );
    let repo_drift = SessionRecord {
        repo: Some("tatari-tv/old".to_string()),
        ..record("/w/new", "/p/-w-new", DEST)
    };
    assert_eq!(
        verify_step(&repo_drift, &row(), SOURCE, None),
        VerifyStep::Reapply {
            expected: DEST.to_string()
        }
    );
}

/// Only the transcript path drifted back to this move's source; cwd, project dir and repo still
/// match. That alone is a revert to re-apply.
///
/// BITES: make the transcript comparison require another field to drift too (`||` -> `&&`) and
/// this returns `Holds`, leaving the row on a deleted transcript.
#[test]
fn verify_step_reapplies_when_only_the_transcript_reverted() {
    let now = record("/w/new", "/p/-w-new", SOURCE);
    assert_eq!(
        verify_step(&now, &row(), SOURCE, None),
        VerifyStep::Reapply {
            expected: SOURCE.to_string()
        }
    );
}

/// Each drift field alone triggers a re-apply: only the cwd, then only the project dir.
///
/// BITES: join any two drift comparisons with `&&` instead of `||` and the single-field drift
/// returns `Holds`.
#[test]
fn verify_step_reapplies_on_any_single_drifted_field() {
    let cwd_only = record("/w/old", "/p/-w-new", DEST);
    let project_only = record("/w/new", "/p/-w-old", DEST);
    for now in [cwd_only, project_only] {
        assert_eq!(
            verify_step(&now, &row(), SOURCE, None),
            VerifyStep::Reapply {
                expected: DEST.to_string()
            },
            "{now:?}"
        );
    }
}

/// Another move of the same id committed after this one: its row names a third transcript. This
/// move must not overwrite it.
///
/// BITES: drop the ownership check and the drifted cwd makes this `Reapply`, which overwrites the
/// later move's row.
#[test]
fn verify_step_leaves_a_row_another_writer_moved() {
    let now = record("/w/third", "/p/-w-third", ELSEWHERE);
    assert_eq!(
        verify_step(&now, &row(), SOURCE, None),
        VerifyStep::Superseded {
            transcript: PathBuf::from(ELSEWHERE)
        }
    );
}

/// Make a FIFO at `path`. Opening one for reading blocks until a writer shows up, which is the
/// hazard the non-regular-file guards exist for.
pub(crate) fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo {}: {}", path.display(), std::io::Error::last_os_error());
}

/// Run `f` on its own thread and fail the test if it has not returned within a few seconds, so a
/// guard that regresses into a blocking FIFO read fails fast instead of hanging the suite.
pub(crate) fn within_deadline<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .expect("blocked on a non-regular file: the guard did not refuse it before reading")
}

const FIXTURE_SID: &str = "f1x71111-0000-0000-0000-000000000000";

/// A source project with a regular parent transcript, ready for a subagent fixture.
fn session_fixture() -> (tempfile::TempDir, Relocation) {
    let tmp = tempfile::TempDir::new().unwrap();
    let source_dir = tmp.path().join("projects").join("-w-old");
    fs::create_dir_all(source_dir.join(FIXTURE_SID).join("subagents")).unwrap();
    fs::write(
        source_dir.join(format!("{FIXTURE_SID}.jsonl")),
        "{\"cwd\":\"/w/old\",\"type\":\"user\"}\n",
    )
    .unwrap();
    let relocation = Relocation::new(FIXTURE_SID, &source_dir, "/w/old", Path::new("/w/new")).unwrap();
    (tmp, relocation)
}

/// A FIFO named like a subagent transcript is refused by path before preflight reads it.
///
/// BITES: drop the regular-file check in `check_parses` and `fs::read` blocks on the FIFO, so the
/// deadline fires.
#[test]
fn preflight_refuses_a_fifo_subagent_transcript_without_blocking() {
    let (tmp, relocation) = session_fixture();
    let fifo = relocation.source_tree().join("subagents").join("agent-a.jsonl");
    mkfifo(&fifo);
    let err = within_deadline(move || {
        check_transcripts_parse(&relocation)
            .map_err(|e| format!("{e:#}"))
            .unwrap_err()
    });
    assert!(err.contains("is not a regular file"), "{err}");
    assert!(err.contains(&fifo.display().to_string()), "{err}");
    drop(tmp);
}

/// The parent transcript gets the same guard.
#[test]
fn preflight_refuses_a_fifo_parent_transcript_without_blocking() {
    let (tmp, relocation) = session_fixture();
    let parent = relocation.source_transcript();
    fs::remove_file(&parent).unwrap();
    mkfifo(&parent);
    let err = within_deadline(move || {
        check_transcripts_parse(&relocation)
            .map_err(|e| format!("{e:#}"))
            .unwrap_err()
    });
    assert!(err.contains("is not a regular file"), "{err}");
    assert!(err.contains(&parent.display().to_string()), "{err}");
    drop(tmp);
}

/// A moved session whose destination `<id>/subagents/` cannot be listed: the staged refresh must
/// report it, not return success with the staged subagents stale.
///
/// BITES: map every `read_dir` error back to "absent" and `copy_staged` returns `Ok`.
#[test]
fn copy_staged_reports_an_unlistable_subagents_dir() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root ignores directory permissions");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let (tmp, relocation) = session_fixture();
    fs::create_dir_all(relocation.dest_dir()).unwrap();
    fs::write(relocation.dest_transcript(), "{}\n").unwrap();
    let subagents = relocation.dest_tree().join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    fs::set_permissions(&subagents, fs::Permissions::from_mode(0o000)).unwrap();
    let staged = tmp.path().join("staged");
    fs::create_dir_all(&staged).unwrap();

    let result = copy_staged(&relocation, &staged);
    fs::set_permissions(&subagents, fs::Permissions::from_mode(0o700)).unwrap();

    let err = format!("{:#}", result.unwrap_err());
    assert!(err.contains(&subagents.display().to_string()), "{err}");
    assert!(err.contains("not refreshed"), "{err}");
}

/// No `<id>/subagents/` at the destination is the common case: the parent alone is refreshed.
#[test]
fn copy_staged_treats_a_missing_subagents_dir_as_absent() {
    let (tmp, relocation) = session_fixture();
    fs::create_dir_all(relocation.dest_dir()).unwrap();
    fs::write(relocation.dest_transcript(), "{}\n").unwrap();
    let staged = tmp.path().join("staged");
    fs::create_dir_all(&staged).unwrap();

    copy_staged(&relocation, &staged).unwrap();
    assert_eq!(fs::read(staged.join(format!("{FIXTURE_SID}.jsonl"))).unwrap(), b"{}\n");
}

/// The staged refresh copies both kinds of subagent file and nothing else.
///
/// BITES: require a name to end in both `.jsonl` and `.meta.json` (`||` -> `&&`) and neither is
/// copied.
#[test]
fn copy_staged_copies_subagent_transcripts_and_meta() {
    let (tmp, relocation) = session_fixture();
    let subagents = relocation.dest_tree().join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    fs::write(relocation.dest_transcript(), "{}\n").unwrap();
    fs::write(subagents.join("agent-a.jsonl"), "{\"a\":1}\n").unwrap();
    fs::write(subagents.join("agent-a.meta.json"), "{\"m\":1}").unwrap();
    fs::write(subagents.join("notes.txt"), "skip").unwrap();
    let staged = tmp.path().join("staged");
    fs::create_dir_all(&staged).unwrap();

    copy_staged(&relocation, &staged).unwrap();
    let staged_subagents = staged.join("subagents");
    assert_eq!(
        fs::read(staged_subagents.join("agent-a.jsonl")).unwrap(),
        b"{\"a\":1}\n"
    );
    assert_eq!(
        fs::read(staged_subagents.join("agent-a.meta.json")).unwrap(),
        b"{\"m\":1}"
    );
    assert!(!staged_subagents.join("notes.txt").exists());
}

/// A concurrent reindex indexed the prepared copy before the commit: the row names the
/// destination, so the prepared copy stays.
///
/// BITES: always roll back and this returns `Rollback`, deleting the file the catalog names.
#[test]
fn pre_commit_failure_keeps_both_when_the_row_names_the_destination() {
    let now = record("/w/new", "/p/-w-new", DEST);
    assert_eq!(pre_commit_failure_step(Some(&now), DEST), PreCommitFailure::KeepBoth);
}

/// The row still names the source, or a third transcript, or is gone: roll back as before.
#[test]
fn pre_commit_failure_rolls_back_otherwise() {
    let at_source = record("/w/old", "/p/-w-old", SOURCE);
    assert_eq!(
        pre_commit_failure_step(Some(&at_source), DEST),
        PreCommitFailure::Rollback
    );
    let elsewhere = record("/w/third", "/p/-w-third", ELSEWHERE);
    assert_eq!(
        pre_commit_failure_step(Some(&elsewhere), DEST),
        PreCommitFailure::Rollback
    );
    assert_eq!(pre_commit_failure_step(None, DEST), PreCommitFailure::Rollback);
}

/// Answers no alias; these fixtures have no git origins, so it is never asked.
struct NoAliases;

impl HostResolver for NoAliases {
    fn hostname(&self, _: &str) -> Option<String> {
        None
    }
}

const GATE_SID: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";

/// Replace the row's efficiency evidence the way `session reindex` does: `repos_touched` and
/// `files_edited` from one `outcome_json` blob.
fn write_evidence(db: &Db, repos: &[(&str, u64)], files_edited: u64) {
    let touched: serde_json::Map<String, serde_json::Value> = repos
        .iter()
        .map(|(k, v)| ((*k).to_string(), serde_json::json!(v)))
        .collect();
    let outcome = serde_json::json!({ "repos-touched": touched, "files-edited": files_edited }).to_string();
    db.set_efficiency_many(&[sessions::EfficiencyWrite {
        session_id: GATE_SID,
        efficiency_json: r#"{"session-id":"x","aggregate":{}}"#,
        cache_read_share: None,
        tool_errors: 0,
        cost_usd: 0.0,
        outcome_json: &outcome,
    }])
    .unwrap();
}

/// A session indexed under a personal-anchored cwd (`repos/scottidler/notes`), zero-edit evidence
/// recorded, and a ready move [`Plan`] to an unanchored dir that the scope gate allows.
fn gate_fixture() -> (tempfile::TempDir, Db, Plan) {
    let tmp = tempfile::TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let roots = vec![base.join("repos")];
    let policy = session::ScopePolicy::new(&roots, &[common::repo::ptn::ReposlugPtn::parse("tatari-tv/*").unwrap()]);
    let source_cwd = base.join("repos/scottidler/notes");
    let target = base.join("elsewhere/scratch");
    fs::create_dir_all(&source_cwd).unwrap();
    fs::create_dir_all(&target).unwrap();
    let claude_dir = base.join("claude");
    let projects = claude_dir.join("projects");
    fs::create_dir_all(claude_dir.join("sessions")).unwrap();
    let source_dir = projects.join(session::project::encode_dir(&source_cwd));
    fs::create_dir_all(&source_dir).unwrap();
    let line = serde_json::json!({
        "type": "user", "cwd": source_cwd.to_string_lossy(), "timestamp": "2026-06-21T10:00:00Z",
        "sessionId": GATE_SID, "message": {"content": "hello"},
    });
    fs::write(source_dir.join(format!("{GATE_SID}.jsonl")), format!("{line}\n")).unwrap();
    let db = Db::open_memory().unwrap();
    sessions::reindex(&db, &projects, &roots).unwrap();

    write_evidence(&db, &[], 0);
    let facts = sessions::destination_facts(&db, GATE_SID, &target, &roots, Timestamp::now()).unwrap();
    let mut hosts = HostPolicy::with_resolver(&[], NoAliases);
    check_scope(&db, GATE_SID, &target, &facts, &policy, &mut hosts).unwrap();

    let old_cwd = source_cwd.to_string_lossy().into_owned();
    let relocation = Relocation::new(GATE_SID, &source_dir, &old_cwd, &target).unwrap();
    let plan = Plan {
        prior_transcript: relocation.source_transcript().to_string_lossy().into_owned(),
        relocation,
        old_cwd,
        target,
        facts,
        claude_dir,
        staged: None,
        scope_policy: policy,
        work_remote_hosts: vec![],
    };
    (tmp, db, plan)
}

/// A concurrent `session reindex` rewrites the touch set between preflight's gate and the commit:
/// the session (settled personal by its cwd anchor) passed the gate into an unanchored dir on a
/// zero-edit touch set, then the efficiency pass records a unanimous work touch set, which makes the
/// destination read Work. The re-check must refuse.
///
/// BITES: drop `check_scope` from `recheck` and it returns `Ok`.
#[test]
fn recheck_reruns_the_scope_gate_on_changed_evidence() {
    let (tmp, db, plan) = gate_fixture();
    let mut hosts = HostPolicy::with_resolver(&[], NoAliases);
    let prepared = prepare(&plan.relocation).unwrap();
    recheck(&db, &prepared, &plan, &mut hosts).unwrap();

    write_evidence(&db, &[("tatari-tv/philo", 1)], 1);
    let err = format!("{:#}", recheck(&db, &prepared, &plan, &mut hosts).unwrap_err());
    assert!(err.contains("scope evidence changed"), "{err}");
    assert!(err.contains("cross-scope"), "{err}");
    prepared.abort().unwrap();
    drop(tmp);
}

/// Make the re-check fail: a registry entry naming the session with this test's own (live) pid.
fn mark_live(plan: &Plan) {
    let entry = serde_json::json!({"pid": std::process::id(), "sessionId": GATE_SID});
    fs::write(plan.claude_dir.join("sessions").join("1.json"), entry.to_string()).unwrap();
}

/// The re-check fails after a reindex already pointed the catalog at the prepared copy: the
/// rollback must not delete the file the row names. Both copies stay and the error says so.
///
/// BITES: send the re-check failure straight to `rollback` (bypassing `abandon`) and the
/// destination the catalog names is deleted.
#[test]
fn recheck_failure_keeps_the_destination_when_the_row_names_it() {
    let (tmp, db, plan) = gate_fixture();
    let dest = plan.relocation.dest_transcript();
    let source = plan.relocation.source_transcript();
    db.relocate(
        GATE_SID,
        &plan.prior_transcript,
        None,
        &RelocateRow {
            cwd: plan.target.to_string_lossy().into_owned(),
            project_dir: plan.relocation.dest_dir().to_string_lossy().into_owned(),
            transcript_path: dest.to_string_lossy().into_owned(),
            facts: plan.facts.clone(),
        },
    )
    .unwrap();
    mark_live(&plan);

    let err = format!("{:#}", execute(&db, plan).unwrap_err());
    assert!(err.contains("session is live"), "{err}");
    assert!(err.contains("both copies were kept"), "{err}");
    assert!(err.contains(&dest.display().to_string()), "{err}");
    assert!(err.contains(&source.display().to_string()), "{err}");
    assert!(dest.is_file(), "the destination the catalog names must survive");
    assert!(source.is_file());
    drop(tmp);
}

/// The ordinary re-check failure: the row still names the source, so the prepared copy goes.
#[test]
fn recheck_failure_rolls_back_when_the_row_names_the_source() {
    let (tmp, db, plan) = gate_fixture();
    let dest = plan.relocation.dest_transcript();
    let source = plan.relocation.source_transcript();
    mark_live(&plan);

    let err = format!("{:#}", execute(&db, plan).unwrap_err());
    assert!(err.contains("session is live"), "{err}");
    assert!(!err.contains("both copies were kept"), "{err}");
    assert!(!dest.exists(), "the prepared copy is rolled back");
    assert!(source.is_file());
    drop(tmp);
}
