//! Reindex: scan `~/.claude/projects`, parse, and upsert into `sessions.db`.
//!
//! Incremental by parent-transcript mtime -- unchanged sessions are skipped. After upserting,
//! a reconcile pass flags rows whose transcripts have been TTL-reaped as `archived`.
//!
//! Repo attribution (schema v10, `docs/design/2026-07-26-report-story-fidelity.md`) resolves on
//! EVERY session on EVERY pass, independent of the content-mtime skip: a session's repo confidence
//! can change with no transcript change at all (its cwd is deleted, or re-cloned as a different
//! repo), so it cannot be gated behind the same skip key as the content columns.
//!
//! Rule 3 (`files-touched`) needs an input this pass cannot have yet. `Outcomes::repos_touched` is
//! written by `efficiency::reindex_efficiency`, which runs AFTER the content reindex, so a session
//! reindexed for the first time has a NULL `outcome_json` while [`reindex`] is running. That is what
//! [`resolve_repos`] is for: the caller runs it once the efficiency pass has written the blobs, and
//! the chain converges within a single `clyde session reindex` instead of needing a second one.
//!
//! Schema v11's parse-derived columns (`activity_at`, `parse_version`) ride the same pass but NOT the
//! same write. A row whose transcript is byte-identical and whose `parse_version` is stale is reported
//! [`Upsert::Backfilled`], collected, and filled in one batch by [`Db::set_parse_derived_many`] after the
//! loop -- deliberately not through the content UPDATE arm, which would NULL every efficiency blob and
//! bump every row's export revision for a transcript that did not change. This costs no extra file
//! I/O: [`reindex`] already parses every session before the upsert loop, so the value is in hand and
//! only the DB write was being skipped. From `PARSE_VERSION` 3 the backfill also re-derives
//! `first_prompt` (in the deferred write) and the body search row (rebuilt inline, in the batch).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use common::repo::{ProbeOutcome, RepoSource, Resolved, Resolver};
use eyre::Result;
use log::{debug, info};
use session::parse::SessionGroups;
use session::{parse, scan};

use crate::db::{Db, IndexedRow, Upsert};
use crate::model::ReindexStats;

/// Rule 3's rank. A session already resolved at this rank or better cannot be improved by the
/// post-efficiency [`resolve_repos`] pass (the write is upgrade-only), so it is skipped there.
const FILES_TOUCHED_RANK: i64 = RepoSource::FilesTouched.rank();

/// Sessions locked, parsed and written together: bounds the lock fds one chunk holds open.
const LOCK_CHUNK: usize = 256;

/// Run a full incremental reindex against `projects_dir`, writing into `db`. `roots` are the
/// configured clone roots rule 4 (`common::repo::from_path_guess`) matches against -- `clyde.yml`'s
/// `repo-roots`, default `[<home>/repos]`.
pub fn reindex(db: &Db, projects_dir: &Path, roots: &[PathBuf]) -> Result<ReindexStats> {
    debug!(
        "index::reindex: projects_dir={} roots={}",
        projects_dir.display(),
        roots.len()
    );
    let files = scan::find_session_files(projects_dir)?;
    let indexed = db.indexed_rows()?;
    let (fresh, unchanged) = partition_unchanged(parse::group_files(&files), &indexed);
    let host = gethostname::gethostname().to_string_lossy().into_owned();

    let mut stats = ReindexStats {
        skipped_unchanged: unchanged.len(),
        ..Default::default()
    };

    // Rows whose transcript is byte-identical but whose parse-derived columns are stale. Collected
    // here and written in ONE trigger-suppressed batch after the loop (`Db::set_parse_derived_many`), never
    // per row: a per-row trigger sandwich would do one DROP/CREATE pair per session and, on a crash
    // between the two, leave the revision trigger permanently dropped. See that method's doc.
    let mut pending_parse_derived: Vec<crate::db::ParseDerivedWrite> = Vec::new();
    // `(session_id, cwd)` of every session parsed this pass, for the repo chain below.
    let mut parsed_cwds: Vec<(String, Option<PathBuf>)> = Vec::new();
    let batch = db.begin_batch()?;
    // Each re-parsed session is parsed and written under its per-session lock (`crate::lock`), so a
    // running `clyde session move` (which holds it from before it reads the row until after verify)
    // is never raced: its session is skipped this pass and a later reindex picks it up. Chunked so a
    // first index of thousands of sessions holds a bounded number of lock fds, while each chunk
    // still parses across cores. A lock drops after its session's upsert, before the batch commits;
    // that is safe because from the first upsert this transaction holds SQLite's write lock until
    // commit, so a move that starts in between cannot commit, and reads only the old row.
    let groups: Vec<_> = fresh.into_iter().collect();
    for chunk in groups.chunks(LOCK_CHUNK) {
        let mut locks = Vec::new();
        let mut lockable = SessionGroups::new();
        for (session_id, group) in chunk {
            // An in-memory store has no other process to exclude.
            if let Some(db_path) = db.path() {
                match crate::lock::try_lock(db_path, session_id)? {
                    Some(lock) => locks.push(lock),
                    None => {
                        info!("index::reindex: session_id={session_id} is locked by a move, skipping this pass");
                        stats.skipped_locked += 1;
                        continue;
                    }
                }
            }
            lockable.insert(session_id.clone(), group.clone());
        }
        for parsed in parse::parse_groups(lockable) {
            let upsert = db.upsert_session(&parsed, &host)?;
            tally(&mut stats, &upsert);
            if upsert == Upsert::Backfilled {
                // The body search row is rebuilt here, inside the batch, rather than carried in the
                // deferred write: holding every backfilled body until after the loop would keep the
                // whole catalog's transcripts in memory. `sessions_body_fts` has no revision trigger.
                db.rebuild_body_fts_of(&parsed.session_id, &parsed.body)?;
                pending_parse_derived.push(crate::db::ParseDerivedWrite {
                    session_id: parsed.session_id.clone(),
                    activity_at: parsed.activity_at,
                    title: parsed.title(),
                    first_prompt: parsed.first_prompt.clone(),
                    modified: parsed.modified,
                });
            }
            parsed_cwds.push((parsed.session_id, parsed.cwd));
        }
        drop(locks);
    }
    stats.scanned = parsed_cwds.len() + unchanged.len() + stats.skipped_locked;

    // The chain still runs for EVERY session, unchanged ones included, on the same inputs as when
    // every transcript was parsed: the routing records (`record_probe`, `record_repo_host`) are
    // refreshed each pass by design. Unchanged sessions take their cwd from the catalog instead of a
    // re-parse. A session skipped for its lock is left out: its row belongs to the running move.
    // Visiting in session-id order keeps rule 2's learned-path writes in the order the single parsed
    // loop produced them.
    let mut work: BTreeMap<&str, Option<&Path>> = BTreeMap::new();
    for (session_id, cwd) in &parsed_cwds {
        work.insert(session_id, cwd.as_deref());
    }
    for (session_id, cwd) in &unchanged {
        work.insert(session_id, cwd.as_deref().map(Path::new));
    }
    let mut resolver = Resolver::new();
    resolver.prewarm(work.values().flatten().copied());
    for (session_id, cwd) in &work {
        if let Some(cwd) = cwd {
            // Rule 3's input comes from the PERSISTED `outcome_json` (empty for a session the
            // efficiency pass has not reached yet); `resolve_repos` closes that gap after it has.
            let repos_touched = db.repos_touched(session_id)?;
            apply_chain(db, &mut resolver, session_id, cwd, &repos_touched, roots)?;
        }
    }
    batch.commit()?;
    stats.backfilled = db.set_parse_derived_many(&pending_parse_derived)?;
    stats.archived = db.reconcile_archived()?;
    info!(
        "index::reindex: scanned={} upserted={} skipped={} locked={} backfilled={} archived={}",
        stats.scanned, stats.upserted, stats.skipped_unchanged, stats.skipped_locked, stats.backfilled, stats.archived
    );
    Ok(stats)
}

/// Split discovered session groups into those that must be parsed and those whose catalog row is
/// already current (same mtime, current `PARSE_VERSION`: [`crate::db::SkipKey::is_unchanged`]). The
/// unchanged ones come back as `(session_id, stored cwd)`, which is all the repo chain needs, so
/// their transcripts are never read.
/// Count one upsert outcome. `SkippedUnchanged` here means another indexer wrote the row between
/// this pass's catalog read and its upsert. `Backfilled` is counted when its batch is written.
fn tally(stats: &mut ReindexStats, upsert: &Upsert) {
    match upsert {
        Upsert::Inserted | Upsert::Updated => stats.upserted += 1,
        Upsert::SkippedUnchanged => stats.skipped_unchanged += 1,
        Upsert::Backfilled => {}
    }
}

fn partition_unchanged<'a>(
    groups: SessionGroups<'a>,
    indexed: &HashMap<String, IndexedRow>,
) -> (SessionGroups<'a>, Vec<(String, Option<String>)>) {
    debug!(
        "index::partition_unchanged: groups={} indexed={}",
        groups.len(),
        indexed.len()
    );
    let mut fresh = SessionGroups::new();
    let mut unchanged = Vec::new();
    for (session_id, group) in groups {
        let row = indexed.get(&session_id);
        match (row, parse::group_modified(&group)) {
            (Some(row), Some(modified)) if row.skip_key.is_unchanged(modified) => {
                unchanged.push((session_id, row.cwd.clone()));
            }
            _ => {
                fresh.insert(session_id, group);
            }
        }
    }
    debug!(
        "index::partition_unchanged: fresh={} unchanged={}",
        fresh.len(),
        unchanged.len()
    );
    (fresh, unchanged)
}

/// Re-run the repo chain over the catalog for every session it could still improve, reading rule 3's
/// `repos_touched` from the now-written `outcome_json`. Returns the number of sessions evaluated.
///
/// Catalog-driven, so it costs no transcript scan and no parse: the cwd and the outcome blob are
/// both columns. Scoped to `repo_rank > files-touched`, so a session already resolved by rule 1 or 2
/// is not re-evaluated for an answer that could not win anyway.
///
/// Call this AFTER `efficiency::reindex_efficiency`. Calling it before is harmless but pointless --
/// every `repos_touched` would still be empty and rule 3 would abstain everywhere.
pub fn resolve_repos(db: &Db, roots: &[PathBuf]) -> Result<usize> {
    debug!("index::resolve_repos: roots={}", roots.len());
    let candidates = db.repo_candidates(FILES_TOUCHED_RANK)?;
    let mut resolver = Resolver::new();
    for candidate in &candidates {
        apply_chain(
            db,
            &mut resolver,
            &candidate.session_id,
            Path::new(&candidate.cwd),
            &candidate.repos_touched,
            roots,
        )?;
    }
    info!(
        "index::resolve_repos: evaluated {} unresolved session(s)",
        candidates.len()
    );
    Ok(candidates.len())
}

/// What the repo chain observes about one cwd, before anything is written: the rule-1 probe and
/// the four-rule resolution.
///
/// The ONE place the chain's steps run, shared by [`apply_chain`] (which persists what it found) and
/// [`destination_facts`] (which must not write). Two copies of the probe/resolve sequence would be two
/// answers to "what repo is this cwd", and a session move gates on one and stores the other.
struct Observation {
    probe: ProbeOutcome,
    resolved: Option<Resolved>,
}

fn observe(
    db: &Db,
    resolver: &mut Resolver,
    cwd: &Path,
    repos_touched: &BTreeMap<String, u64>,
    roots: &[PathBuf],
) -> Observation {
    // `Resolver::probe` is memoized, so this shares the same pair of `git` invocations `resolve`
    // makes for rule 1. Rule 2 READS `repo_paths` through `db`; nothing here writes.
    let probe = resolver.probe(cwd);
    let resolved = resolver.resolve(cwd, db, repos_touched, roots);
    Observation { probe, resolved }
}

/// Run the four-rule chain for one session and persist what it found: the upgrade-only
/// `sessions.repo` write, plus the learned-path record on a rule-1 hit.
///
/// Shared by [`reindex`] and [`resolve_repos`] so the two passes can never diverge on WHICH rules
/// run or on what a hit records -- the only difference between them is where `repos_touched` and the
/// cwd came from.
fn apply_chain(
    db: &Db,
    resolver: &mut Resolver,
    session_id: &str,
    cwd: &Path,
    repos_touched: &BTreeMap<String, u64>,
    roots: &[PathBuf],
) -> Result<()> {
    let Observation { probe, resolved } = observe(db, resolver, cwd, repos_touched, roots);
    // Every session write below is held to the cwd this chain probed: an unchanged session takes no
    // lock, so a `clyde session move` may have committed since `cwd` was read, and facts about the
    // OLD cwd (a rank-0 git origin above all, which no later pass can downgrade) must not land on
    // the moved row. A mismatch writes nothing; the next pass resolves the current cwd.
    let observed = cwd.to_string_lossy();
    let if_cwd = Some(observed.as_ref());
    // Record the NEGATIVE first, before the attribution is written. This is the observation the
    // routing gate needs and the only thing that separates the Problem 1 leak (the session ran with
    // no origin, a remote appeared later, a later probe succeeded) from an ordinary teammate whose
    // remote was there all along. clyde always looks AFTER the session ran, so no timestamp
    // comparison can tell those apart: only the earlier FAILED observation can.
    //
    // `Db::record_probe` writes only for a CONCLUSIVE outcome and refuses everything else, so a
    // `safe.directory` refusal, a vanished drive, a blocked root, or a containment rejection records
    // nothing and locks nothing out.
    db.record_probe(session_id, if_cwd, &probe, Utc::now())?;
    // Persist the HOST alongside, when the probe resolved one. Without it a later host-policy change
    // could only be applied by a live reprobe, which is the retro-observation defect the probe record
    // exists to close. Rows indexed before v13 keep a NULL host and are handled strip-only. The slug
    // rides with it (schema v14): the pair is what a re-pointed checkout is checked against.
    // An origin git reported but nobody can parse is also a fact about the current remote: without
    // it, a checkout re-pointed at one keeps its old slug's host trust (PR #96 review).
    if let (Some(host), Some(slug)) = (probe.resolved_host(), probe.resolved_slug()) {
        db.record_repo_host(session_id, if_cwd, host, slug)?;
    } else if probe == ProbeOutcome::UnparseableOrigin {
        db.record_unparseable_origin(session_id, if_cwd)?;
    }

    let Some(resolved) = resolved else {
        return Ok(());
    };
    db.upsert_repo(session_id, if_cwd, &resolved)?;
    // Every rule-1 (GitOrigin) success is fresh live evidence for rule 2's learned map:
    // latest-observation-wins, so a path deleted and re-cloned as a different repo self-corrects
    // (see the design doc's "opposite write policies").
    if resolved.source == RepoSource::GitOrigin {
        db.record_repo_path(&cwd.to_string_lossy(), &resolved.repo, Utc::now())?;
    }
    Ok(())
}

/// The repo and routing facts a session would carry if its cwd were `cwd`, computed without writing
/// anything: the columns `Db::relocate` REPLACES, in the form the catalog stores them.
///
/// The scope gate (`crate::relocate::scope_gate`) classifies these and the commit writes these, so
/// the gate and the stored state cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestFacts {
    /// The live rule-1 probe of the cwd. Kept whole, because [`Self::classifiable`] reads which
    /// non-answer it was, and the columns below cannot tell `Indeterminate` from `NotARepo`.
    pub probe: ProbeOutcome,
    /// The four-rule chain's answer: `repo`, `repo_source`, `repo_rank`. `None` when every rule
    /// declined, written as the unresolved default (NULL, NULL, rank 99).
    pub resolved: Option<Resolved>,
    /// `repo_probe`: the conclusive-negative stamp, `Some` only for `NoOrigin` / `NotARepo`, the
    /// same rule `Db::record_probe` enforces.
    pub repo_probe: Option<String>,
    /// `repo_host`: the host a resolved origin came from.
    pub repo_host: Option<String>,
    /// `repo_host_slug`: the slug a resolved origin parsed to, or
    /// [`common::repo::UNPARSEABLE_ORIGIN_SLUG`] for an origin git reported that does not parse.
    pub repo_host_slug: Option<String>,
}

impl DestFacts {
    fn from_observation(observation: Observation, now: DateTime<Utc>) -> Self {
        let Observation { probe, resolved } = observation;
        let repo_probe = probe.is_conclusive_negative().then(|| probe.stamp(now));
        let repo_host = probe.resolved_host().map(str::to_string);
        // A replace, not `apply_chain`'s update: `record_unparseable_origin` keeps the old row's host
        // because the old host was observed at the same cwd. A moved session's old host was observed
        // somewhere else, so it goes. The pairing refuses Work before the host is read anyway.
        let repo_host_slug = match &probe {
            ProbeOutcome::UnparseableOrigin => Some(common::repo::UNPARSEABLE_ORIGIN_SLUG.to_string()),
            other => other.resolved_slug().map(str::to_string),
        };
        Self {
            probe,
            resolved,
            repo_probe,
            repo_host,
            repo_host_slug,
        }
    }

    /// Whether these facts can be classified at all.
    ///
    /// `false` for [`ProbeOutcome::Indeterminate`] (git did not answer: the dir is gone, git is
    /// absent, `safe.directory` refused) and [`ProbeOutcome::OutsideRoot`] (the containment check
    /// rejected git's answer). Both record nothing, so the classifier would decide on the rules below
    /// rule 1, and the next reindex that DOES observe the remote could decide differently. A gate
    /// that cannot establish the destination's scope refuses rather than guesses.
    ///
    /// `Blocked` (the cwd's repo is `$HOME`) IS classifiable: clyde declines it on every pass, so the
    /// answer the gate sees is the answer every later pass sees.
    pub fn classifiable(&self) -> bool {
        !matches!(self.probe, ProbeOutcome::Indeterminate | ProbeOutcome::OutsideRoot)
    }
}

/// The [`DestFacts`] for `session_id` if its cwd were `cwd`: the same probe and four-rule chain
/// [`reindex`] runs, with this session's rule-3 input (`repos_touched`) read from the catalog, and NO
/// writes -- no probe record, no host, no repo, no learned path.
///
/// `now` stamps a conclusive negative, as `Db::record_probe` would. A fresh [`Resolver`] per call, so
/// the probe is live rather than a memo from an earlier pass.
pub fn destination_facts(
    db: &Db,
    session_id: &str,
    cwd: &Path,
    roots: &[PathBuf],
    now: DateTime<Utc>,
) -> Result<DestFacts> {
    debug!(
        "index::destination_facts: session_id={session_id} cwd={} roots={}",
        cwd.display(),
        roots.len()
    );
    let repos_touched = db.repos_touched(session_id)?;
    let mut resolver = Resolver::new();
    let facts = DestFacts::from_observation(observe(db, &mut resolver, cwd, &repos_touched, roots), now);
    debug!(
        "index::destination_facts: session_id={session_id} probe={} repo={:?} classifiable={}",
        facts.probe.as_str(),
        facts.resolved.as_ref().map(|r| (&r.repo, r.source)),
        facts.classifiable()
    );
    Ok(facts)
}

#[cfg(test)]
mod tests;
