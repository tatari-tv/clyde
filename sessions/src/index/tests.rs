#![allow(clippy::unwrap_used)]

use super::*;
use crate::Db;
use common::repo::PathMap;
use session::SessionFile;
use std::fs;
use std::path::Path;
use std::process::Command;

const UUID_A: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";
const UUID_LIVE: &str = "1a2b3c4d-0000-4000-8000-000000000001";
const UUID_VANISHED_NEW: &str = "1a2b3c4d-0000-4000-8000-000000000002";

fn write(path: &Path, lines: &[&str]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, lines.join("\n")).unwrap();
}

fn git_init(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let s = Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(s.success());
}

fn add_origin(dir: &Path, url: &str) {
    let s = Command::new("git")
        .args(["remote", "add", "origin", url])
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(s.success());
}

fn user_message(cwd: &Path, session_id: &str, timestamp: &str) -> String {
    format!(
        r#"{{"type":"user","cwd":"{}","timestamp":"{timestamp}","sessionId":"{session_id}","message":{{"content":"hello"}}}}"#,
        cwd.display()
    )
}

#[test]
fn reindex_ingests_then_skips_unchanged() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let proj = projects.join("-home-saidler-repos-tatari-tv-marquee");
    write(
        &proj.join(format!("{UUID_A}.jsonl")),
        &[
            r#"{"type":"user","cwd":"/home/saidler/repos/tatari-tv/marquee","gitBranch":"main","timestamp":"2026-06-21T10:00:00Z","message":{"content":"set up the terraform marquee bucket"}}"#,
            r#"{"type":"ai-title","aiTitle":"Terraform Marquee bucket","sessionId":"x"}"#,
            r#"{"type":"assistant","timestamp":"2026-06-21T10:00:05Z","message":{"model":"claude-opus-4-8","content":[{"type":"text","text":"creating the S3 bucket in us-east-1"}]}}"#,
        ],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    let stats = reindex(&db, &projects, &repo_roots).unwrap();
    assert_eq!(stats.scanned, 1);
    assert_eq!(stats.upserted, 1);
    assert_eq!(stats.skipped_unchanged, 0);
    assert_eq!(db.count().unwrap(), 1);

    // Search reaches the indexed record by title and by body-only term.
    assert_eq!(
        db.search("terraform", None, false, crate::SortBy::Relevance)
            .unwrap()
            .count,
        1
    );
    assert_eq!(
        db.search("us-east-1", None, false, crate::SortBy::Relevance)
            .unwrap()
            .count,
        1
    );

    let rec = db.get(UUID_A).unwrap().unwrap();
    assert_eq!(rec.title.as_deref(), Some("Terraform Marquee bucket"));
    assert_eq!(rec.git_branch.as_deref(), Some("main"));

    // A second reindex with no file changes skips everything.
    let stats2 = reindex(&db, &projects, &repo_roots).unwrap();
    assert_eq!(stats2.scanned, 1);
    assert_eq!(stats2.upserted, 0);
    assert_eq!(stats2.skipped_unchanged, 1);
}

#[test]
fn reindex_preserves_tags_across_runs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let path = projects.join("proj").join(format!("{UUID_A}.jsonl"));
    write(
        &path,
        &[r#"{"type":"user","timestamp":"2026-06-21T10:00:00Z","message":{"content":"hello"}}"#],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();
    db.set_tags(UUID_A, &["keepme".into()]).unwrap();

    // Rewrite with new content; whether the second reindex re-upserts (mtime advanced) or
    // skips (coarse mtime resolution), the user tag must survive either path.
    write(
        &path,
        &[r#"{"type":"user","timestamp":"2026-06-21T11:00:00Z","message":{"content":"hello again"}}"#],
    );
    reindex(&db, &projects, &repo_roots).unwrap();

    let rec = db.get(UUID_A).unwrap().unwrap();
    assert_eq!(rec.tags, vec!["keepme".to_string()], "tags survive reindex");
}

#[test]
fn reindex_empty_projects_is_ok() {
    let tmp = tempfile::TempDir::new().unwrap();
    let db = Db::open_memory().unwrap();
    let stats = reindex(&db, &tmp.path().join("nonexistent"), &[tmp.path().join("repos")]).unwrap();
    assert_eq!(stats, crate::ReindexStats::default());
}

/// AC: a reindex populates `repo`, `repo_source`, `repo_rank`, and one `repo_paths` row for a
/// session whose cwd exists.
#[test]
fn reindex_persists_repo_attribution_for_a_live_worktree() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("repos")
        .join("tatari-tv")
        .join("clyde");
    git_init(&repo_dir);
    add_origin(&repo_dir, "git@github.com:tatari-tv/clyde.git");

    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_LIVE}.jsonl")),
        &[&user_message(&repo_dir, UUID_LIVE, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();

    let row = db.repo_of(UUID_LIVE).unwrap().unwrap();
    assert_eq!(row.repo.as_deref(), Some("tatari-tv/clyde"));
    assert_eq!(row.source.as_deref(), Some("git-origin"));
    assert_eq!(row.rank, 0);
    assert_eq!(
        db.repo_for_path(&repo_dir),
        Some("tatari-tv/clyde".to_string()),
        "every rule-1 success records the cwd into repo_paths"
    );
}

/// The decay-regression test, the doc's whole point: a session resolved once at rank 0 keeps its
/// answer after the directory that produced it is gone, AND a brand-new session at that same
/// vanished path still resolves via `KnownPath` (rule 2), because rule 1 recorded the mapping into
/// `repo_paths` while the directory was alive.
#[test]
fn reindex_decay_regression_keeps_prior_repo_and_resolves_new_session_via_known_path() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("repos")
        .join("tatari-tv")
        .join("clyde")
        .join("main");
    git_init(&repo_dir);
    add_origin(&repo_dir, "git@github.com:tatari-tv/clyde.git");

    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_A}.jsonl")),
        &[&user_message(&repo_dir, UUID_A, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();

    let row = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(row.repo.as_deref(), Some("tatari-tv/clyde"));
    assert_eq!(row.source.as_deref(), Some("git-origin"));
    assert_eq!(row.rank, 0);

    // The worktree is cleaned up -- exactly the `clyde-ft`/`clyde-report` sibling-worktree churn
    // the design doc measures. A brand-new session lands at the SAME now-vanished path.
    fs::remove_dir_all(&repo_dir).unwrap();
    assert!(!repo_dir.exists());
    write(
        &projects.join("proj").join(format!("{UUID_VANISHED_NEW}.jsonl")),
        &[&user_message(&repo_dir, UUID_VANISHED_NEW, "2026-06-25T10:00:00Z")],
    );

    reindex(&db, &projects, &repo_roots).unwrap();

    // UUID_A's transcript did not change, but repo resolution ran again anyway (it is not gated
    // behind the content-mtime skip) -- rule 1 now fails (dir gone), so rule 2 would answer
    // `KnownPath` at rank 1. The strictly-improving write REJECTS that: the stored rank-0 answer
    // must survive untouched.
    let after = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(
        after.repo.as_deref(),
        Some("tatari-tv/clyde"),
        "the decay regression: repo must not change"
    );
    assert_eq!(
        after.source.as_deref(),
        Some("git-origin"),
        "provenance must not regress either"
    );
    assert_eq!(after.rank, 0);

    // The NEW session at the same vanished path resolves via the learned map (rule 2), not rule 4's
    // guess -- `repo_paths` was populated while the directory was alive, on the FIRST reindex.
    let new = db.repo_of(UUID_VANISHED_NEW).unwrap().unwrap();
    assert_eq!(new.repo.as_deref(), Some("tatari-tv/clyde"));
    assert_eq!(new.source.as_deref(), Some("known-path"));
    assert_eq!(new.rank, 1);
}

/// AC (Phase 3): a session whose cwd rules 1, 2, and 4 all decline -- the `$HOME`/temp-dir case
/// worth `$1,900.07` in the measured window -- is attributed to the repo it actually EDITED FILES
/// IN, with source `files-touched`.
///
/// The two-pass shape is the point: `reindex` runs before the efficiency pass has written any
/// `outcome_json`, so rule 3 has no input and the session is left unresolved. `resolve_repos`, run
/// after that pass, is what closes it inside the same `clyde session reindex`.
#[test]
fn resolve_repos_attributes_a_cold_cwd_session_by_the_files_it_edited() {
    let tmp = tempfile::TempDir::new().unwrap();
    // Not a git repo, and not under the repo root: rule 1 finds no origin, rule 2 has no learned
    // entry, rule 4 cannot pattern-match.
    let scratch = tmp.path().canonicalize().unwrap().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_A}.jsonl")),
        &[&user_message(&scratch, UUID_A, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();
    assert_eq!(
        db.repo_of(UUID_A).unwrap().unwrap().rank,
        99,
        "no rule can serve this cwd before outcomes exist"
    );

    // What the efficiency pass writes once it has read the transcript: this session edited three
    // files in one repo and one in another, so the argmax is unique.
    db.set_efficiency_many(&[crate::EfficiencyWrite {
        session_id: UUID_A,
        efficiency_json: "{}",
        cache_read_share: None,
        tool_errors: 0,
        cost_usd: 0.0,
        outcome_json: r#"{"repos-touched":{"tatari-tv/clyde":3,"scottidler/dotfiles":1}}"#,
    }])
    .unwrap();

    let evaluated = resolve_repos(&db, &repo_roots).unwrap();
    assert_eq!(evaluated, 1, "only the unresolved session is re-evaluated");

    let row = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(row.repo.as_deref(), Some("tatari-tv/clyde"));
    assert_eq!(row.source.as_deref(), Some("files-touched"));
    assert_eq!(row.rank, 2);
}

/// Rule 3 ABSTAINS on a tie rather than picking the lexicographically first slug: a tie is evidence
/// of ambiguity, and a slug-ordered winner would fire precisely in the cold-cwd case rule 3 exists
/// to serve. Measured cost of this choice (Phase 0): 7 sessions / `$159.42`.
#[test]
fn resolve_repos_abstains_when_the_files_touched_argmax_ties() {
    let tmp = tempfile::TempDir::new().unwrap();
    let scratch = tmp.path().canonicalize().unwrap().join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_A}.jsonl")),
        &[&user_message(&scratch, UUID_A, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();
    db.set_efficiency_many(&[crate::EfficiencyWrite {
        session_id: UUID_A,
        efficiency_json: "{}",
        cache_read_share: None,
        tool_errors: 0,
        cost_usd: 0.0,
        outcome_json: r#"{"repos-touched":{"tatari-tv/appsec-hiring-plan":1,"tatari-tv/appsec-screening":1}}"#,
    }])
    .unwrap();

    resolve_repos(&db, &repo_roots).unwrap();

    let row = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(row.repo, None, "a tie attributes to nothing, not to the first slug");
    assert_eq!(row.rank, 99);
}

/// A session already resolved by rule 1 is not a candidate for the post-efficiency pass at all:
/// the write is upgrade-only, so re-running the chain for it could only produce a no-op, and the
/// `repo_rank > files-touched` filter is what keeps the pass cheap on a large catalog.
#[test]
fn resolve_repos_skips_sessions_already_resolved_at_a_better_rank() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("repos")
        .join("tatari-tv")
        .join("clyde");
    git_init(&repo_dir);
    add_origin(&repo_dir, "git@github.com:tatari-tv/clyde.git");
    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_LIVE}.jsonl")),
        &[&user_message(&repo_dir, UUID_LIVE, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &repo_roots).unwrap();
    // Even with a files-touched signal pointing somewhere ELSE, the rank-0 answer stands.
    db.set_efficiency_many(&[crate::EfficiencyWrite {
        session_id: UUID_LIVE,
        efficiency_json: "{}",
        cache_read_share: None,
        tool_errors: 0,
        cost_usd: 0.0,
        outcome_json: r#"{"repos-touched":{"someone/else":9}}"#,
    }])
    .unwrap();

    assert_eq!(resolve_repos(&db, &repo_roots).unwrap(), 0, "nothing left to improve");
    assert_eq!(
        db.repo_of(UUID_LIVE).unwrap().unwrap().repo.as_deref(),
        Some("tatari-tv/clyde")
    );
}

/// An unchanged transcript is not re-parsed, but the repo chain still runs for it on the STORED cwd:
/// an origin added after the first pass is picked up on the second even though the transcript's
/// mtime never moved. Skipping the chain for unchanged sessions would leave the repo unresolved.
#[test]
fn reindex_runs_the_repo_chain_for_unchanged_sessions_from_the_stored_cwd() {
    let tmp = tempfile::TempDir::new().unwrap();
    let repo_dir = tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("repos")
        .join("tatari-tv")
        .join("clyde");
    git_init(&repo_dir);

    let projects = tmp.path().join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_LIVE}.jsonl")),
        &[&user_message(&repo_dir, UUID_LIVE, "2026-06-21T10:00:00Z")],
    );

    let db = Db::open_memory().unwrap();
    let repo_roots: Vec<PathBuf> = vec![];
    reindex(&db, &projects, &repo_roots).unwrap();
    assert_eq!(db.repo_of(UUID_LIVE).unwrap().unwrap().repo, None, "no origin yet");

    add_origin(&repo_dir, "git@github.com:tatari-tv/clyde.git");
    let stats = reindex(&db, &projects, &repo_roots).unwrap();
    assert_eq!(stats.skipped_unchanged, 1, "the transcript did not change");
    assert_eq!(stats.upserted, 0);

    let row = db.repo_of(UUID_LIVE).unwrap().unwrap();
    assert_eq!(row.repo.as_deref(), Some("tatari-tv/clyde"));
    assert_eq!(row.source.as_deref(), Some("git-origin"));
}

fn session_file(path: &Path, group_id: &str) -> SessionFile {
    SessionFile {
        path: path.to_path_buf(),
        group_id: group_id.to_string(),
        kind: session::SessionFileKind::Parent,
    }
}

fn indexed_row(modified: chrono::DateTime<Utc>, parse_version: Option<i64>, cwd: &str) -> IndexedRow {
    IndexedRow {
        skip_key: crate::db::SkipKey {
            modified: Some(modified),
            parse_version,
        },
        cwd: Some(cwd.to_string()),
    }
}

#[test]
fn partition_unchanged_skips_only_rows_with_the_same_mtime_and_current_parse_version() {
    let tmp = tempfile::TempDir::new().unwrap();
    let ids = ["unchanged", "stale-version", "grown", "new"];
    let files: Vec<SessionFile> = ids
        .iter()
        .map(|id| {
            let path = tmp.path().join(format!("{id}.jsonl"));
            write(&path, &["{}"]);
            session_file(&path, id)
        })
        .collect();
    // Each row's stored mtime is its OWN file's, so only the field under test differs.
    let mtime = |i: usize| session::parse::group_modified(&[&files[i]]).unwrap();
    let current = Some(session::PARSE_VERSION);

    let mut indexed = HashMap::new();
    indexed.insert(
        "unchanged".to_string(),
        indexed_row(mtime(0), current, "/cwd/unchanged"),
    );
    indexed.insert(
        "stale-version".to_string(),
        indexed_row(mtime(1), Some(session::PARSE_VERSION - 1), "/cwd/stale"),
    );
    indexed.insert(
        "grown".to_string(),
        indexed_row(mtime(2) - chrono::Duration::seconds(60), current, "/cwd/grown"),
    );

    let (fresh, unchanged) = partition_unchanged(parse::group_files(&files), &indexed);

    assert_eq!(
        unchanged,
        vec![("unchanged".to_string(), Some("/cwd/unchanged".to_string()))]
    );
    let fresh_ids: Vec<&str> = fresh.keys().map(String::as_str).collect();
    assert_eq!(fresh_ids, vec!["grown", "new", "stale-version"]);
}

/// A subagent transcript that grew moves the group's mtime, so the session is re-parsed even though
/// its parent file is untouched: the skip key is the MAX mtime across the group, as parsing records.
#[test]
fn partition_unchanged_reparses_a_session_whose_subagent_grew() {
    let tmp = tempfile::TempDir::new().unwrap();
    let parent = tmp.path().join("parent.jsonl");
    let subagent = tmp.path().join("subagent.jsonl");
    write(&parent, &["{}"]);
    write(&subagent, &["{}"]);
    let parent_mtime = session::parse::group_modified(&[&session_file(&parent, "s")]).unwrap();
    fs::File::options()
        .write(true)
        .open(&subagent)
        .unwrap()
        .set_modified(std::time::SystemTime::from(
            parent_mtime + chrono::Duration::seconds(60),
        ))
        .unwrap();

    let files = vec![
        session_file(&parent, "s"),
        SessionFile {
            path: subagent,
            group_id: "s".to_string(),
            kind: session::SessionFileKind::Subagent,
        },
    ];
    let mut indexed = HashMap::new();
    indexed.insert(
        "s".to_string(),
        indexed_row(parent_mtime, Some(session::PARSE_VERSION), "/cwd"),
    );

    let (fresh, unchanged) = partition_unchanged(parse::group_files(&files), &indexed);
    assert!(unchanged.is_empty());
    assert_eq!(fresh.keys().collect::<Vec<_>>(), vec!["s"]);
}

// ---------------------------------------------------------------------------------------------
// `destination_facts`: the chain's observation of a cwd, with no writes.
// ---------------------------------------------------------------------------------------------

fn dest_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// Seed one session at `cwd` through a real reindex and return the db.
fn indexed_at(tmp: &Path, cwd: &Path, roots: &[PathBuf]) -> Db {
    let projects = tmp.join("projects");
    write(
        &projects.join("proj").join(format!("{UUID_A}.jsonl")),
        &[&user_message(cwd, UUID_A, "2026-06-21T10:00:00Z")],
    );
    let db = Db::open_memory().unwrap();
    reindex(&db, &projects, roots).unwrap();
    db
}

/// The destination's facts are computed, and NOTHING about the session or the learned-path map
/// changes: not the probe record, not the host, not the repo, not `repo_paths`.
///
/// BITES: call `apply_chain` from `destination_facts` instead of `observe` and the row's repo becomes
/// `tatari-tv/philo` and `repo_paths` learns the target.
#[test]
fn destination_facts_observes_the_target_without_writing() {
    let tmp = tempfile::TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let roots = vec![base.join("repos")];
    let source = base.join("plain");
    fs::create_dir_all(&source).unwrap();
    let target = base.join("elsewhere").join("philo");
    git_init(&target);
    add_origin(&target, "git@github.com:tatari-tv/philo.git");
    let db = indexed_at(&base, &source, &roots);
    let before = (
        db.repo_of(UUID_A).unwrap(),
        db.probe_of(UUID_A).unwrap(),
        db.scope_evidence(UUID_A).unwrap(),
    );

    let facts = destination_facts(&db, UUID_A, &target, &roots, dest_now()).unwrap();

    assert_eq!(
        facts.probe,
        ProbeOutcome::Resolved {
            slug: "tatari-tv/philo".to_string(),
            host: "github.com".to_string()
        }
    );
    assert_eq!(
        facts.resolved,
        Some(Resolved {
            repo: "tatari-tv/philo".to_string(),
            source: RepoSource::GitOrigin
        })
    );
    assert_eq!(facts.repo_probe, None, "a resolved origin is not a negative");
    assert_eq!(facts.repo_host.as_deref(), Some("github.com"));
    assert_eq!(facts.repo_host_slug.as_deref(), Some("tatari-tv/philo"));
    assert!(facts.classifiable());

    let after = (
        db.repo_of(UUID_A).unwrap(),
        db.probe_of(UUID_A).unwrap(),
        db.scope_evidence(UUID_A).unwrap(),
    );
    assert_eq!(after, before, "destination_facts wrote to the session row");
    assert_eq!(db.repo_for_path(&target), None, "destination_facts learned a path");
}

/// The facts are the SAME steps `reindex` persists: a session actually indexed at the target ends
/// up with the repo, probe token, host and slug the facts predicted. Covers a conclusive negative
/// (a git repo with no origin, under a root, so rule 4 guesses) and a git origin.
///
/// BITES: drop the `is_conclusive_negative` guard in `from_observation` and the no-origin case
/// predicts a stamp for `Resolved`, or stamp nothing and the no-origin case disagrees with reindex.
#[test]
fn destination_facts_matches_what_reindex_persists() {
    for (owner, origin) in [
        ("tatari-tv", None),
        ("scottidler", Some("git@github.com:scottidler/loopr.git")),
    ] {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let roots = vec![base.join("repos")];
        let target = base.join("repos").join(owner).join("thing");
        git_init(&target);
        if let Some(url) = origin {
            add_origin(&target, url);
        }
        let probe_db = indexed_at(&base, &base, &roots);
        let facts = destination_facts(&probe_db, UUID_A, &target, &roots, dest_now()).unwrap();

        let fresh = tempfile::TempDir::new().unwrap();
        let db = indexed_at(fresh.path(), &target, &roots);
        let attribution = db.repo_of(UUID_A).unwrap().unwrap();
        assert_eq!(
            attribution.repo.as_deref(),
            facts.resolved.as_ref().map(|r| r.repo.as_str()),
            "{owner}"
        );
        assert_eq!(
            attribution.source.as_deref(),
            facts.resolved.as_ref().map(|r| r.source.as_str()),
            "{owner}"
        );
        let stored = db.probe_of(UUID_A).unwrap();
        assert_eq!(
            stored.as_deref().and_then(ProbeOutcome::from_stamp),
            facts.repo_probe.as_deref().and_then(ProbeOutcome::from_stamp),
            "{owner}: probe token"
        );
        assert_eq!(stored.is_some(), facts.repo_probe.is_some(), "{owner}");
        let evidence = db.scope_evidence(UUID_A).unwrap();
        assert_eq!(evidence.repo_host, facts.repo_host, "{owner}");
        assert_eq!(evidence.repo_host_slug, facts.repo_host_slug, "{owner}");
    }
}

/// A target git cannot answer about is not classifiable: a vanished dir probes `Indeterminate`.
#[test]
fn destination_facts_for_a_missing_dir_is_not_classifiable() {
    let tmp = tempfile::TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let roots = vec![base.join("repos")];
    let db = indexed_at(&base, &base, &roots);
    let facts = destination_facts(&db, UUID_A, &base.join("gone"), &roots, dest_now()).unwrap();
    assert_eq!(facts.probe, ProbeOutcome::Indeterminate);
    assert_eq!(
        facts.repo_probe, None,
        "an indeterminate probe is never a recorded negative"
    );
    assert!(!facts.classifiable());
}

/// An origin git reports but nobody can parse records the sentinel slug and NO host, so the pairing
/// refuses Work at the destination.
#[test]
fn destination_facts_for_an_unparseable_origin_records_the_sentinel() {
    let tmp = tempfile::TempDir::new().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let roots = vec![base.join("repos")];
    let target = base.join("local-origin");
    git_init(&target);
    add_origin(&target, "/srv/git/some-local-path");
    let db = indexed_at(&base, &base, &roots);
    let facts = destination_facts(&db, UUID_A, &target, &roots, dest_now()).unwrap();
    assert_eq!(facts.probe, ProbeOutcome::UnparseableOrigin);
    assert_eq!(
        facts.repo_host_slug.as_deref(),
        Some(common::repo::UNPARSEABLE_ORIGIN_SLUG)
    );
    assert_eq!(facts.repo_host, None);
    assert!(facts.classifiable());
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
    let free_path = projects.join("-work-b").join(format!("{UUID_LIVE}.jsonl"));
    write(&locked_path, &[&user_message(&cwd, UUID_A, "2026-06-21T10:00:00Z")]);
    write(&free_path, &[&user_message(&cwd, UUID_LIVE, "2026-06-21T10:00:00Z")]);
    let db_path = tmp.path().join("sessions.db");
    let db = Db::open_at(&db_path).unwrap();
    let roots = vec![tmp.path().join("repos")];
    reindex(&db, &projects, &roots).unwrap();
    let locked_before = db.get(UUID_A).unwrap().unwrap();
    let free_before = db.get(UUID_LIVE).unwrap().unwrap();

    // Both transcripts grow; the move holds UUID_A's lock.
    for (path, id) in [(&locked_path, UUID_A), (&free_path, UUID_LIVE)] {
        write(
            path,
            &[
                &user_message(&cwd, id, "2026-06-21T10:00:00Z"),
                &user_message(&cwd, id, "2026-06-21T11:00:00Z"),
            ],
        );
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();
    }
    let held = crate::lock::lock_for_move(&db_path, UUID_A).unwrap();

    let stats = reindex(&db, &projects, &roots).unwrap();
    assert_eq!(stats.skipped_locked, 1, "{stats:?}");
    assert_eq!(stats.upserted, 1, "the unlocked session still indexes: {stats:?}");
    assert_eq!(
        db.get(UUID_A).unwrap().unwrap(),
        locked_before,
        "the locked row is untouched"
    );
    assert_ne!(db.get(UUID_LIVE).unwrap().unwrap().n_msgs, free_before.n_msgs);

    drop(held);
    let stats = reindex(&db, &projects, &roots).unwrap();
    assert_eq!(stats.skipped_locked, 0, "{stats:?}");
    assert_ne!(db.get(UUID_A).unwrap().unwrap().n_msgs, locked_before.n_msgs);
}

/// Point `UUID_A`'s row at `new_cwd` the way a committed `clyde session move` does: a path-guess
/// repo (rank 3) and no probe stamp, host or slug.
fn simulate_move(db: &Db, new_cwd: &Path) {
    let rec = db.get(UUID_A).unwrap().unwrap();
    db.relocate(
        UUID_A,
        rec.transcript_path.to_str().unwrap(),
        None,
        &crate::RelocateRow {
            cwd: new_cwd.to_string_lossy().into_owned(),
            project_dir: "/moved".to_string(),
            transcript_path: format!("/moved/{UUID_A}.jsonl"),
            facts: DestFacts {
                probe: ProbeOutcome::NotARepo,
                resolved: Some(Resolved {
                    repo: "scottidler/moved".to_string(),
                    source: RepoSource::PathGuess,
                }),
                repo_probe: None,
                repo_host: None,
                repo_host_slug: None,
            },
        },
    )
    .unwrap();
}

/// The session's repo and routing columns, plus its rank.
fn repo_state(db: &Db) -> (Option<crate::GateEvidence>, Option<i64>) {
    (
        db.gate_evidence(UUID_A).unwrap(),
        db.repo_of(UUID_A).unwrap().map(|r| r.rank),
    )
}

/// Every repo-chain write is held to the cwd the chain observed. A move committed after the
/// reindex read the row: the chain then probes the OLD cwd, and none of its facts may land on the
/// moved row. With the stale cwd, `record_probe`, `record_repo_host`, `record_unparseable_origin`
/// and `upsert_repo` all write nothing; with the current cwd they write as before.
///
/// BITES: drop `cwd IS ?5` from `upsert_repo` and the stale rank-0 git origin overwrites the moved
/// row's path guess.
#[test]
fn repo_chain_writes_skip_a_row_whose_cwd_moved() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let old_cwd = tmp.path().join("elsewhere/old");
    let new_cwd = tmp.path().join("moved/here");
    write(
        &projects.join("-elsewhere-old").join(format!("{UUID_A}.jsonl")),
        &[&user_message(&old_cwd, UUID_A, "2026-06-21T10:00:00Z")],
    );
    let db = Db::open_memory().unwrap();
    reindex(&db, &projects, &[tmp.path().join("repos")]).unwrap();
    simulate_move(&db, &new_cwd);
    let moved = repo_state(&db);
    let stale = old_cwd.to_string_lossy().into_owned();
    let stale = Some(stale.as_str());

    let origin = Resolved {
        repo: "tatari-tv/philo".to_string(),
        source: RepoSource::GitOrigin,
    };
    db.record_probe(UUID_A, stale, &ProbeOutcome::NotARepo, Utc::now())
        .unwrap();
    db.record_repo_host(UUID_A, stale, "github.com", "tatari-tv/philo")
        .unwrap();
    db.record_unparseable_origin(UUID_A, stale).unwrap();
    db.upsert_repo(UUID_A, stale, &origin).unwrap();
    assert_eq!(
        repo_state(&db),
        moved,
        "no write keyed on the old cwd may touch the moved row"
    );

    // The current cwd still writes: normal resolution is unchanged.
    let current = new_cwd.to_string_lossy().into_owned();
    db.upsert_repo(UUID_A, Some(&current), &origin).unwrap();
    assert_eq!(
        db.repo_of(UUID_A).unwrap().unwrap().repo.as_deref(),
        Some("tatari-tv/philo")
    );
}

/// The wiring: `apply_chain` over a git checkout at the OLD cwd, run after the move committed,
/// leaves the moved row as the move wrote it.
#[test]
fn apply_chain_on_a_stale_cwd_leaves_the_moved_row_alone() {
    let tmp = tempfile::TempDir::new().unwrap();
    let projects = tmp.path().join("projects");
    let old_cwd = tmp.path().join("elsewhere/philo");
    git_init(&old_cwd);
    add_origin(&old_cwd, "git@github.com:tatari-tv/philo.git");
    write(
        &projects.join("-elsewhere-philo").join(format!("{UUID_A}.jsonl")),
        &[&user_message(&old_cwd, UUID_A, "2026-06-21T10:00:00Z")],
    );
    let roots = vec![tmp.path().join("repos")];
    let db = Db::open_memory().unwrap();
    reindex(&db, &projects, &roots).unwrap();
    assert_eq!(
        db.repo_of(UUID_A).unwrap().unwrap().repo.as_deref(),
        Some("tatari-tv/philo"),
        "control: the chain resolves the checkout before the move"
    );
    simulate_move(&db, &tmp.path().join("moved/here"));
    let moved = repo_state(&db);

    apply_chain(&db, &mut Resolver::new(), UUID_A, &old_cwd, &BTreeMap::new(), &roots).unwrap();
    assert_eq!(repo_state(&db), moved);
}
