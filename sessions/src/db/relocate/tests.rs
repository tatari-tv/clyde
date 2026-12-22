#![allow(clippy::unwrap_used)]

use super::*;
use chrono::{DateTime, Utc};
use common::repo::{ProbeOutcome, RepoSource, Resolved};
use session::ParsedSession;
use std::path::PathBuf;

const UUID_A: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";
const OLD_CWD: &str = "/home/u/elsewhere/old";
const NEW_CWD: &str = "/home/u/repos/tatari-tv/newrepo";
/// The seeded row's `transcript_path`: `parsed`'s first `jsonl_paths` entry.
const OLD_TRANSCRIPT: &str = "/home/u/.claude/projects/-home-u-elsewhere-old/a.jsonl";

fn dt(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

fn parsed(session_id: &str) -> ParsedSession {
    ParsedSession {
        session_id: session_id.to_string(),
        cwd: Some(PathBuf::from(OLD_CWD)),
        project_dir: PathBuf::from("/home/u/.claude/projects/-home-u-elsewhere-old"),
        ai_title: Some("test session".into()),
        first_prompt: None,
        command_name: None,
        git_branch: None,
        model: None,
        n_msgs: 1,
        created: None,
        activity_at: None,
        modified: dt("2026-06-21T10:00:00Z"),
        body: "body".into(),
        jsonl_paths: vec![PathBuf::from(OLD_TRANSCRIPT)],
    }
}

/// A row carrying every column `Db::relocate` must leave alone, plus a rank-0 repo and old routing
/// facts it must replace, and `archived = 1` it must clear.
fn seed_full(db: &Db) {
    db.upsert_session(&parsed(UUID_A), "desk").unwrap();
    db.set_tags(UUID_A, &["keepme".into()]).unwrap();
    db.set_scope_override(UUID_A, "work", "operator said so", "u@desk", dt("2026-07-01T00:00:00Z"))
        .unwrap();
    db.conn
        .execute(
            "UPDATE sessions SET repo = 'tatari-tv/old', repo_source = 'git-origin', repo_rank = 0, \
             repo_probe = 'no-origin@2026-06-01T00:00:00+00:00', repo_host = 'github.com', \
             repo_host_slug = 'tatari-tv/old', scope = 'work', enriched_modified = '2026-06-21T10:00:00+00:00', \
             summary = 'kept summary', efficiency_json = '{}', archived = 1 WHERE session_id = ?1",
            params![UUID_A],
        )
        .unwrap();
}

/// The columns `Db::relocate` must NOT write, read raw.
#[derive(Debug, PartialEq, Eq)]
struct Untouched {
    modified: String,
    scope: Option<String>,
    scope_override: Option<String>,
    enriched_modified: Option<String>,
    tags: String,
    summary: Option<String>,
    efficiency_json: Option<String>,
}

fn untouched(db: &Db) -> Untouched {
    db.conn
        .query_row(
            "SELECT modified, scope, scope_override, enriched_modified, tags, summary, efficiency_json \
             FROM sessions WHERE session_id = ?1",
            params![UUID_A],
            |r| {
                Ok(Untouched {
                    modified: r.get(0)?,
                    scope: r.get(1)?,
                    scope_override: r.get(2)?,
                    enriched_modified: r.get(3)?,
                    tags: r.get(4)?,
                    summary: r.get(5)?,
                    efficiency_json: r.get(6)?,
                })
            },
        )
        .unwrap()
}

fn row(facts: DestFacts) -> RelocateRow {
    RelocateRow {
        cwd: NEW_CWD.to_string(),
        project_dir: "/home/u/.claude/projects/-home-u-repos-tatari-tv-newrepo".to_string(),
        transcript_path: format!("/home/u/.claude/projects/-home-u-repos-tatari-tv-newrepo/{UUID_A}.jsonl"),
        facts,
    }
}

fn path_guess_facts() -> DestFacts {
    DestFacts {
        probe: ProbeOutcome::NotARepo,
        resolved: Some(Resolved {
            repo: "tatari-tv/newrepo".to_string(),
            source: RepoSource::PathGuess,
        }),
        repo_probe: Some("not-a-repo@2026-12-02T00:00:00+00:00".to_string()),
        repo_host: None,
        repo_host_slug: None,
    }
}

/// The write set, and the REPLACE: a rank-3 path guess replaces a rank-0 git origin, which
/// `upsert_repo`'s upgrade-only guard would refuse. Old routing facts are replaced too, including
/// clearing `repo_host`/`repo_host_slug` to NULL.
///
/// BITES: route the repo through `upsert_repo`'s `?2 < repo_rank` guard and `repo` stays
/// `tatari-tv/old`; drop `archived = 0` and the row stays archived.
#[test]
fn relocate_replaces_location_and_repo_facts_even_over_a_better_rank() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let before = untouched(&db);

    db.relocate(UUID_A, OLD_TRANSCRIPT, None, &row(path_guess_facts()))
        .unwrap();

    let rec = db.get(UUID_A).unwrap().unwrap();
    assert_eq!(rec.cwd.as_deref(), Some(NEW_CWD));
    assert_eq!(
        rec.project_dir,
        "/home/u/.claude/projects/-home-u-repos-tatari-tv-newrepo"
    );
    assert_eq!(
        rec.transcript_path,
        format!("/home/u/.claude/projects/-home-u-repos-tatari-tv-newrepo/{UUID_A}.jsonl")
    );
    assert!(!rec.archived, "relocate clears archived");
    let attribution = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(attribution.repo.as_deref(), Some("tatari-tv/newrepo"));
    assert_eq!(attribution.source.as_deref(), Some("path-guess"));
    assert_eq!(attribution.rank, 3);
    let evidence = db.scope_evidence(UUID_A).unwrap();
    assert_eq!(
        evidence.repo_probe.as_deref(),
        Some("not-a-repo@2026-12-02T00:00:00+00:00")
    );
    assert_eq!(evidence.repo_host, None, "the old cwd's host is replaced, not kept");
    assert_eq!(evidence.repo_host_slug, None);

    assert_eq!(
        untouched(&db),
        before,
        "modified, scope, scope_override, enriched_modified, tags, summary, efficiency are not written"
    );
}

/// Unresolved destination facts write the unresolved default and clear the old probe record, which
/// `record_probe` alone never does.
///
/// BITES: write the repo only when `resolved` is `Some` and the old `tatari-tv/old` survives.
#[test]
fn relocate_with_no_resolution_writes_the_unresolved_default() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let facts = DestFacts {
        probe: ProbeOutcome::Blocked,
        resolved: None,
        repo_probe: None,
        repo_host: None,
        repo_host_slug: None,
    };
    db.relocate(UUID_A, OLD_TRANSCRIPT, None, &row(facts)).unwrap();
    let attribution = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(attribution.repo, None);
    assert_eq!(attribution.source, None);
    assert_eq!(attribution.rank, UNRESOLVED_RANK);
    assert_eq!(
        db.probe_of(UUID_A).unwrap(),
        None,
        "the old cwd's negative does not follow the session"
    );
}

/// A resolved origin writes its host and slug.
#[test]
fn relocate_writes_a_resolved_hosts_pair() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let facts = DestFacts {
        probe: ProbeOutcome::Resolved {
            slug: "tatari-tv/philo".to_string(),
            host: "github.com".to_string(),
        },
        resolved: Some(Resolved {
            repo: "tatari-tv/philo".to_string(),
            source: RepoSource::GitOrigin,
        }),
        repo_probe: None,
        repo_host: Some("github.com".to_string()),
        repo_host_slug: Some("tatari-tv/philo".to_string()),
    };
    db.relocate(UUID_A, OLD_TRANSCRIPT, None, &row(facts)).unwrap();
    let evidence = db.scope_evidence(UUID_A).unwrap();
    assert_eq!(evidence.repo_host.as_deref(), Some("github.com"));
    assert_eq!(evidence.repo_host_slug.as_deref(), Some("tatari-tv/philo"));
    assert_eq!(evidence.repo_probe, None);
    assert_eq!(db.repo_of(UUID_A).unwrap().unwrap().rank, 0);
}

/// The commit point fails loudly on an absent row, so the caller rolls the files back.
///
/// BITES: return `Ok` on zero rows and this passes `is_ok`.
#[test]
fn relocate_of_an_absent_session_is_an_error() {
    let db = Db::open_memory().unwrap();
    let err = db
        .relocate(UUID_A, OLD_TRANSCRIPT, None, &row(path_guess_facts()))
        .unwrap_err();
    assert!(err.to_string().contains("matched 0 catalog rows"), "{err}");
    assert_eq!(db.count().unwrap(), 0);
}

/// The compare-and-swap: a row whose `transcript_path` is no longer the value the caller read (a
/// concurrent move of the same id committed first) is not written, and the call errors so the
/// caller rolls back.
///
/// BITES: drop `AND transcript_path = ?11` and the second move overwrites the first's row.
#[test]
fn relocate_refuses_when_another_writer_moved_the_row_first() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let first = row(path_guess_facts());
    db.relocate(UUID_A, OLD_TRANSCRIPT, None, &first).unwrap();
    let after_first = (db.get(UUID_A).unwrap().unwrap(), db.repo_of(UUID_A).unwrap().unwrap());

    let second = RelocateRow {
        cwd: "/home/u/repos/tatari-tv/third".to_string(),
        project_dir: "/home/u/.claude/projects/-home-u-repos-tatari-tv-third".to_string(),
        transcript_path: format!("/home/u/.claude/projects/-home-u-repos-tatari-tv-third/{UUID_A}.jsonl"),
        facts: DestFacts {
            resolved: None,
            ..path_guess_facts()
        },
    };
    let err = db.relocate(UUID_A, OLD_TRANSCRIPT, None, &second).unwrap_err();
    assert!(err.to_string().contains("matched 0 catalog rows"), "{err}");
    assert!(err.to_string().contains("another writer moved it"), "{err}");
    assert_eq!(
        (db.get(UUID_A).unwrap().unwrap(), db.repo_of(UUID_A).unwrap().unwrap()),
        after_first,
        "the losing move writes nothing"
    );

    db.relocate(UUID_A, &first.transcript_path, None, &second).unwrap();
    assert_eq!(
        db.get(UUID_A).unwrap().unwrap().cwd.as_deref(),
        Some("/home/u/repos/tatari-tv/third")
    );
}

/// Everything a refused commit must leave as it was: the row as read, its repo, and the gate inputs.
fn whole_row(db: &Db) -> (crate::SessionRecord, Untouched, Option<GateEvidence>) {
    (
        db.get(UUID_A).unwrap().unwrap(),
        untouched(db),
        db.gate_evidence(UUID_A).unwrap(),
    )
}

/// The evidence the gate read still holds, including NULL columns (`outcome_json` is NULL on the
/// seeded row): the commit goes through.
///
/// BITES: compare with `=` instead of `IS` and the NULL `outcome_json` never matches.
#[test]
fn relocate_commits_when_the_gate_evidence_still_holds() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let evidence = db.gate_evidence(UUID_A).unwrap().unwrap();
    assert_eq!(evidence.outcome_json, None, "the NULL-safe case is exercised");
    db.relocate(UUID_A, OLD_TRANSCRIPT, Some(&evidence), &row(path_guess_facts()))
        .unwrap();
    assert_eq!(db.get(UUID_A).unwrap().unwrap().cwd.as_deref(), Some(NEW_CWD));
}

/// A concurrent `session reindex` rewrites `outcome_json` (the touch set) after the gate read its
/// evidence and before the commit: the commit refuses and writes nothing.
///
/// BITES: drop the evidence terms from the UPDATE's WHERE and the move commits on stale evidence.
#[test]
fn relocate_refuses_when_outcome_json_changed_after_the_gate() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let evidence = db.gate_evidence(UUID_A).unwrap().unwrap();
    db.set_efficiency_many(&[crate::EfficiencyWrite {
        session_id: UUID_A,
        efficiency_json: r#"{"session-id":"x","aggregate":{}}"#,
        cache_read_share: None,
        tool_errors: 0,
        cost_usd: 0.0,
        outcome_json: r#"{"repos-touched":{"scottidler/notes":1},"files-edited":1}"#,
    }])
    .unwrap();
    let before = whole_row(&db);

    let err = db
        .relocate(UUID_A, OLD_TRANSCRIPT, Some(&evidence), &row(path_guess_facts()))
        .unwrap_err();
    assert!(err.to_string().contains("scope evidence changed"), "{err}");
    assert_eq!(whole_row(&db), before, "a refused commit writes nothing");
}

/// An operator sets `scope_override` after the gate read its evidence: the commit refuses and
/// writes nothing.
///
/// BITES: drop `scope_override IS ?20` and the move commits past the new override.
#[test]
fn relocate_refuses_when_scope_override_changed_after_the_gate() {
    let db = Db::open_memory().unwrap();
    seed_full(&db);
    let evidence = db.gate_evidence(UUID_A).unwrap().unwrap();
    db.set_scope_override(
        UUID_A,
        "personal",
        "changed my mind",
        "u@desk",
        dt("2026-12-02T00:00:00Z"),
    )
    .unwrap();
    let before = whole_row(&db);

    let err = db
        .relocate(UUID_A, OLD_TRANSCRIPT, Some(&evidence), &row(path_guess_facts()))
        .unwrap_err();
    assert!(err.to_string().contains("scope evidence changed"), "{err}");
    assert_eq!(whole_row(&db), before, "a refused commit writes nothing");
}
