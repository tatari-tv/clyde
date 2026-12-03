#![allow(clippy::unwrap_used)]

use super::*;
use crate::db::RelocateRow;
use crate::index::{destination_facts, reindex};
use chrono::{DateTime, Utc};
use common::repo::ptn::ReposlugPtn;
use session::{Basis, Scope};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

const UUID_A: &str = "9d4c1f28-7a3b-4a9c-93b1-6e2a90d1f042";
const PERSONAL_ORIGIN: &str = "git@github.com:scottidler/loopr.git";
const WORK_ORIGIN: &str = "git@github.com:tatari-tv/philo.git";

/// Answers no alias: every host in these tests is the literal allowlisted `github.com`, so no
/// `ssh -G` is ever needed, and none may be spawned.
struct NullResolver;

impl HostResolver for NullResolver {
    fn hostname(&self, _: &str) -> Option<String> {
        None
    }
}

fn hosts() -> HostPolicy<NullResolver> {
    HostPolicy::with_resolver(&["github.com".to_string()], NullResolver)
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-02T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

/// A temp tree: `<base>/repos` is the ONE configured root, with `tatari-tv/*` as the work pattern.
/// Anything outside `<base>/repos` is unanchored.
struct Fixture {
    tmp: tempfile::TempDir,
    base: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        Self { tmp, base }
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.base.join("repos")]
    }

    fn policy(&self) -> ScopePolicy {
        ScopePolicy::new(&self.roots(), &[ReposlugPtn::parse("tatari-tv/*").unwrap()])
    }

    fn projects(&self) -> PathBuf {
        self.base.join("projects")
    }

    /// A git checkout at `<base>/<rel>` with `origin`.
    fn checkout(&self, rel: &str, origin: &str) -> PathBuf {
        let dir = self.base.join(rel);
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["remote", "add", "origin", origin]);
        dir
    }

    /// A plain directory at `<base>/<rel>`.
    fn plain(&self, rel: &str) -> PathBuf {
        let dir = self.base.join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Index one session whose primary cwd is `cwd`, filed where Claude Code would file it.
    fn index_session_at(&self, cwd: &Path) -> Db {
        let dir = self.projects().join(session::project::encode_dir(cwd));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{UUID_A}.jsonl")),
            format!(
                r#"{{"type":"user","cwd":"{}","timestamp":"2026-06-21T10:00:00Z","sessionId":"{UUID_A}","message":{{"content":"hello"}}}}"#,
                cwd.display()
            ),
        )
        .unwrap();
        let db = Db::open_memory().unwrap();
        reindex(&db, &self.projects(), &self.roots()).unwrap();
        db
    }

    fn gate(&self, db: &Db, target: &Path) -> ScopeGate {
        let facts = destination_facts(db, UUID_A, target, &self.roots(), now()).unwrap();
        scope_gate(db, UUID_A, target, &facts, &self.policy(), &mut hosts()).unwrap()
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git").args(args).current_dir(dir).status().unwrap();
    assert!(status.success(), "git {args:?} in {}", dir.display());
}

fn refused_scopes(gate: &ScopeGate) -> (Scope, Scope) {
    match gate {
        ScopeGate::Refused(ScopeRefusal::CrossScope { source, destination }) => (source.scope, destination.scope),
        other => panic!("expected a cross-scope refusal, got {other:?}"),
    }
}

/// Criterion 1, the leak the gate exists to stop: two UNANCHORED checkouts, one with a personal
/// origin and one with an allowlisted work origin. Anchor equality admits this (both `Unanchored`);
/// `classify_row` refuses it in both directions. The row's stored `scope` is NULL, as the panel asked.
///
/// BITES: compare `source.basis`/anchors instead of `scope`, or return `Allowed` unconditionally, and
/// this reads `Allowed`.
#[test]
fn gate_refuses_personal_to_work_between_unanchored_checkouts() {
    let fx = Fixture::new();
    let personal = fx.checkout("elsewhere/loopr", PERSONAL_ORIGIN);
    let work = fx.checkout("elsewhere/philo", WORK_ORIGIN);

    let db = fx.index_session_at(&personal);
    let gate = fx.gate(&db, &work);
    assert_eq!(refused_scopes(&gate), (Scope::Personal, Scope::Work));

    let fx2 = Fixture::new();
    let personal2 = fx2.checkout("elsewhere/loopr", PERSONAL_ORIGIN);
    let work2 = fx2.checkout("elsewhere/philo", WORK_ORIGIN);
    let db2 = fx2.index_session_at(&work2);
    assert_eq!(
        refused_scopes(&fx2.gate(&db2, &personal2)),
        (Scope::Work, Scope::Personal)
    );
}

/// Criterion 2, the false refusal anchor equality made: an unanchored checkout with a work origin
/// (Work by git origin) into a work-anchored directory (Work by cwd anchor). Different anchors, same
/// scope: allowed.
///
/// BITES: refuse when `source.basis != destination.basis` and this reads `Refused`.
#[test]
fn gate_allows_unanchored_work_origin_into_a_work_anchored_dir() {
    let fx = Fixture::new();
    let source = fx.checkout("elsewhere/philo", WORK_ORIGIN);
    let target = fx.plain("repos/tatari-tv/philo");
    let db = fx.index_session_at(&source);
    match fx.gate(&db, &target) {
        ScopeGate::Allowed {
            source, destination, ..
        } => {
            assert_eq!(source.scope, Scope::Work);
            assert_eq!(source.basis, Basis::GitOrigin);
            assert_eq!(destination.scope, Scope::Work);
            assert_eq!(destination.basis, Basis::CwdAnchor);
        }
        other => panic!("expected Allowed, got {other:?}"),
    }
}

/// `scope_override` counts on the SOURCE side only: an operator's `work` on a personal checkout
/// makes the session Work, and the personal destination is classified fresh, so it is refused.
///
/// BITES: carry the row's `scope_override` into the destination evidence and both sides read Work.
#[test]
fn gate_does_not_carry_the_override_to_the_destination() {
    let fx = Fixture::new();
    let source = fx.checkout("elsewhere/loopr", PERSONAL_ORIGIN);
    let target = fx.checkout("elsewhere/other", PERSONAL_ORIGIN);
    let db = fx.index_session_at(&source);
    db.set_scope_override(UUID_A, "work", "operator says work", "u@desk", now())
        .unwrap();
    let gate = fx.gate(&db, &target);
    assert_eq!(refused_scopes(&gate), (Scope::Work, Scope::Personal));
    let ScopeGate::Refused(refusal) = gate else {
        unreachable!()
    };
    assert_eq!(
        refusal.to_string(),
        "refusing a cross-scope move: the session is work (by Override) and the target is personal (by GitOrigin)"
    );
}

/// The destination is classified on ITS probe record, not the source row's. The source is a plain
/// dir, so its row carries a conclusive negative; the destination is a checkout with a work origin.
///
/// BITES: leave the row's `repo_probe` in the destination evidence and the work origin is refused
/// as probe-negative, both sides read personal, and the move is allowed.
#[test]
fn gate_classifies_the_destination_on_its_own_probe_record() {
    let fx = Fixture::new();
    let source = fx.plain("elsewhere/scratch");
    let target = fx.checkout("elsewhere/philo", WORK_ORIGIN);
    let db = fx.index_session_at(&source);
    assert_eq!(refused_scopes(&fx.gate(&db, &target)), (Scope::Personal, Scope::Work));
}

/// The destination is classified on ITS remote host, not the source row's. The source's origin
/// names a work org on a host that is not allowlisted; the destination's is on `github.com`.
///
/// BITES: leave the row's `repo_host` in the destination evidence and the destination is
/// host-refused too, both sides read personal, and the move is allowed.
#[test]
fn gate_classifies_the_destination_on_its_own_host() {
    let fx = Fixture::new();
    let source = fx.checkout("elsewhere/mirror", "git@evil.example.com:tatari-tv/philo.git");
    let target = fx.checkout("elsewhere/philo", WORK_ORIGIN);
    let db = fx.index_session_at(&source);
    assert_eq!(refused_scopes(&fx.gate(&db, &target)), (Scope::Personal, Scope::Work));
}

/// A destination whose scope cannot be established is refused even when both sides would read
/// personal: the next pass that does observe a remote could decide otherwise.
///
/// BITES: drop the `classifiable()` check and this reads `Allowed` (personal by touch set).
#[test]
fn gate_refuses_an_unclassifiable_destination() {
    let fx = Fixture::new();
    let source = fx.checkout("elsewhere/loopr", PERSONAL_ORIGIN);
    let db = fx.index_session_at(&source);
    let gate = fx.gate(&db, &fx.base.join("vanished"));
    assert_eq!(
        gate,
        ScopeGate::Refused(ScopeRefusal::Unclassifiable {
            probe: ProbeOutcome::Indeterminate
        })
    );
}

/// The audit's leak: a session under a personal-anchored dir (settled Personal) moved to an
/// unanchored plain dir. The destination also reads Personal, but by the touch set with no evidence
/// yet (the lazy reindex never fills it), so it is provisional: once the efficiency pass records a
/// unanimous work touch set it would read Work, where the source anchor would have held it Personal.
///
/// BITES: drop the `settled` check and this reads `Allowed` (personal on both sides).
#[test]
fn gate_refuses_a_settled_source_into_a_provisional_destination() {
    let fx = Fixture::new();
    let source = fx.plain("repos/scottidler/notes");
    let target = fx.plain("elsewhere/scratch");
    let db = fx.index_session_at(&source);
    let gate = fx.gate(&db, &target);
    let ScopeGate::Refused(ScopeRefusal::Provisional { source, destination }) = &gate else {
        panic!("expected a provisional refusal, got {gate:?}");
    };
    assert_eq!(
        (source.scope, source.basis, source.settled),
        (Scope::Personal, Basis::CwdAnchor, true)
    );
    assert_eq!(
        (destination.scope, destination.basis, destination.settled),
        (Scope::Personal, Basis::TouchSet, false)
    );
    let ScopeGate::Refused(refusal) = gate else {
        unreachable!()
    };
    assert_eq!(
        refusal.to_string(),
        "refusing the move: the session is settled personal (by CwdAnchor) but the target's personal \
         (by TouchSet) is provisional and a later pass may reclassify it"
    );
}

/// The converse stays open: a provisional source may move to a settled destination of the same
/// scope, and a settled source to a settled destination.
#[test]
fn gate_allows_a_settled_destination_of_the_same_scope() {
    let fx = Fixture::new();
    let source = fx.plain("elsewhere/scratch");
    let target = fx.plain("repos/scottidler/notes");
    let db = fx.index_session_at(&source);
    assert!(matches!(fx.gate(&db, &target), ScopeGate::Allowed { .. }));

    let fx2 = Fixture::new();
    let source2 = fx2.plain("repos/scottidler/notes");
    let target2 = fx2.plain("repos/scottidler/other");
    let db2 = fx2.index_session_at(&source2);
    assert!(matches!(fx2.gate(&db2, &target2), ScopeGate::Allowed { .. }));
}

/// A session absent from the catalog is an error, not a refusal or an allow.
#[test]
fn gate_errors_on_an_absent_session() {
    let fx = Fixture::new();
    let target = fx.plain("repos/tatari-tv/philo");
    let db = Db::open_memory().unwrap();
    let facts = destination_facts(&db, UUID_A, &target, &fx.roots(), now()).unwrap();
    let err = scope_gate(&db, UUID_A, &target, &facts, &fx.policy(), &mut hosts()).unwrap_err();
    assert!(err.to_string().contains("not in the catalog"), "{err}");
}

/// Criterion 3, end to end on real files: move a session from an unanchored work checkout (rank-0
/// git origin) into a work-anchored plain dir (rank-3 path guess) through Phase 2's
/// `prepare`/`finish` with `Db::relocate` as the commit. Afterwards:
///
/// - `reconcile_archived` leaves the row unarchived (the source file is gone; the row names the
///   target)
/// - `scope_override` is unchanged
/// - the next `reindex` reports the session skipped-unchanged (mtime kept, `modified` not written)
/// - `repo` is the TARGET's slug, though the old one had the better rank
///
/// BITES: drop `transcript_path` from `Db::relocate` and reconcile archives the row; write
/// `modified` and the reindex re-parses it; route the repo through `upsert_repo` and `repo` stays
/// `tatari-tv/philo`.
#[test]
fn relocated_row_survives_reconcile_and_reindex() {
    let fx = Fixture::new();
    let source = fx.checkout("elsewhere/philo", WORK_ORIGIN);
    let target = fx.plain("repos/tatari-tv/newrepo");
    let db = fx.index_session_at(&source);
    db.set_scope_override(UUID_A, "work", "operator says work", "u@desk", now())
        .unwrap();
    let before = db.get(UUID_A).unwrap().unwrap();
    assert_eq!(
        db.repo_of(UUID_A).unwrap().unwrap().rank,
        0,
        "old repo is a rank-0 git origin"
    );
    let override_before = db.scope_overrides().unwrap();
    assert_eq!(override_before.len(), 1);

    let facts = destination_facts(&db, UUID_A, &target, &fx.roots(), now()).unwrap();
    let ScopeGate::Allowed { evidence, .. } =
        scope_gate(&db, UUID_A, &target, &facts, &fx.policy(), &mut hosts()).unwrap()
    else {
        panic!("expected Allowed");
    };
    let relocation = session::relocate::Relocation::new(
        UUID_A,
        Path::new(&before.project_dir),
        before.cwd.as_deref().unwrap(),
        &target,
    )
    .unwrap();
    let prepared = session::relocate::prepare(&relocation).unwrap();
    db.relocate(
        UUID_A,
        before.transcript_path.to_str().unwrap(),
        Some(&evidence),
        &RelocateRow {
            cwd: target.to_str().unwrap().to_string(),
            project_dir: relocation.dest_dir().to_str().unwrap().to_string(),
            transcript_path: relocation.dest_transcript().to_str().unwrap().to_string(),
            facts,
        },
    )
    .unwrap();
    assert!(matches!(
        session::relocate::finish(prepared).unwrap(),
        session::relocate::Finished::Removed { ref leftovers } if leftovers.is_empty()
    ));
    assert!(!relocation.source_transcript().exists());

    assert_eq!(db.reconcile_archived().unwrap(), 0);
    let after = db.get(UUID_A).unwrap().unwrap();
    assert!(
        !after.archived,
        "reconcile_archived must leave the relocated row unarchived"
    );
    assert_eq!(
        db.scope_overrides().unwrap(),
        override_before,
        "scope_override unchanged"
    );

    let stats = reindex(&db, &fx.projects(), &fx.roots()).unwrap();
    assert_eq!(stats.scanned, 1);
    assert_eq!(stats.skipped_unchanged, 1, "{stats:?}");
    assert_eq!(stats.upserted, 0, "{stats:?}");
    assert_eq!(stats.archived, 0, "{stats:?}");

    let rec = db.get(UUID_A).unwrap().unwrap();
    assert_eq!(rec.cwd.as_deref(), target.to_str());
    assert_eq!(
        rec.modified, before.modified,
        "the move keeps the mtime and the row's modified"
    );
    let attribution = db.repo_of(UUID_A).unwrap().unwrap();
    assert_eq!(attribution.repo.as_deref(), Some("tatari-tv/newrepo"));
    assert_eq!(attribution.source.as_deref(), Some("path-guess"));
    assert_eq!(attribution.rank, 3);
    drop(fx.tmp);
}
