//! `clyde session move`: relocate one session under another project directory.
//!
//! The thin shell over `session::relocate` (rewrite, prepare, finish) and `sessions` (destination
//! facts, scope gate, `Db::relocate`). Order, with the commit as the single point of no return:
//! move lock -> preflight (read-only, every refusal) -> prepare -> re-check -> commit -> finish ->
//! staged refresh -> verify. Before the commit any failure rolls back and exits 1; after it,
//! failures warn. The per-session move lock is held throughout. Design:
//! `docs/plan/2026-12-02-clyde-session-move.md`.

mod live;

use std::fs;
use std::path::{Path, PathBuf};

use colored::Colorize;
use common::repo::host::{HostPolicy, HostResolver};
use eyre::{Context, Result, bail};
use jiff::Timestamp;
use report::fmt::short_id;
use session::relocate::{Finished, Prepared, Relocation, Rewrite, finish, prepare, rewrite_transcript};
use sessions::{Db, DestFacts, GateEvidence, RelocateRow, ScopeGate, SessionRecord};

use crate::cli::MoveArgs;
use crate::resume::{AutoPick, resolve_query_with, settle};
use crate::{display_title, lazy_reindex, record_location};
use live::LiveGuard;

/// Claude Code's override of the project dir name. When set it does not use `enc(target)`.
const PROJECT_DIR_NAME_ENV: &str = "CLAUDE_CODE_PROJECT_DIR_NAME";

/// Everything the commit needs, proven by [`preflight`].
struct Plan {
    relocation: Relocation,
    old_cwd: String,
    /// The row's `transcript_path` as read before any file was written: the commit's
    /// compare-and-swap value, so a concurrent move of the same id that committed first wins.
    prior_transcript: String,
    target: PathBuf,
    facts: DestFacts,
    claude_dir: PathBuf,
    staged: Option<PathBuf>,
    /// The scope gate's policy, kept so the pre-commit re-check can run the gate again: a
    /// concurrent `session reindex` rewrites `outcome_json` (the touch set both sides classify on).
    scope_policy: session::ScopePolicy,
    work_remote_hosts: Vec<String>,
}

enum Preflight {
    Ready(Box<Plan>),
    /// The canonical target is already the session's cwd: nothing to do, exit 0.
    AlreadyThere {
        dir: PathBuf,
    },
}

pub(crate) fn cmd_move(db: &Db, db_path: &Path, args: MoveArgs) -> Result<()> {
    log::debug!(
        "cmd_move: query={:?} to={} no_reindex={}",
        args.query,
        args.to.display(),
        args.no_reindex
    );
    if std::env::var_os(PROJECT_DIR_NAME_ENV).is_some() {
        bail!(
            "{PROJECT_DIR_NAME_ENV} is set: Claude Code would not file the session under the project dir clyde computes"
        );
    }
    // Canonicalized: Claude Code encodes the physical path (design doc, Phase 0 (c)).
    let target = args
        .to
        .canonicalize()
        .with_context(|| format!("--to {} is not an existing directory", args.to.display()))?;
    if !target.is_dir() {
        bail!("--to {} is not a directory", target.display());
    }
    let cfg = common::config::load().context("failed to load clyde config for the move")?;

    lazy_reindex(db, args.no_reindex);
    let resolution = resolve_query_with(db, &args.query, AutoPick::IdOnly)?;
    let Some((id, announce)) = settle(resolution, &args.query) else {
        bail!("cancelled");
    };
    // Held until this function returns: preflight, commit, finish, staged refresh, verify.
    let _guard = sessions::lock::lock_for_move(db_path, &id)?;
    let rec = db
        .get(&id)?
        .ok_or_else(|| eyre::eyre!("session {id} resolved but not found in the catalog"))?;
    if announce {
        eprintln!(
            "→ moving {}  {}  {}",
            short_id(&rec.session_id),
            record_location(&rec),
            display_title(&rec)
        );
    }

    let plan = match preflight(db, &cfg, &rec, &target)? {
        Preflight::AlreadyThere { dir } => {
            println!("already in {}", dir.display());
            return Ok(());
        }
        Preflight::Ready(plan) => *plan,
    };
    execute(db, plan)
}

/// Every read-only refusal, in the doc's order. Nothing is written.
fn preflight(db: &Db, cfg: &common::config::Config, rec: &SessionRecord, target: &Path) -> Result<Preflight> {
    let id = rec.session_id.as_str();
    let Some(old_cwd) = rec.cwd.as_deref().filter(|c| !c.is_empty()) else {
        bail!("session {id} has no recorded cwd; there is no primary cwd to move");
    };
    if !rec.transcript_path.is_file() {
        bail!("session {id} has no live transcript (staged-only or TTL-reaped); `claude --resume` cannot attach to it");
    }
    let source_dir = PathBuf::from(&rec.project_dir);
    let (projects_root, claude_dir) = roots_of(&source_dir)?;

    // Same canonical cwd is a no-op; the same encoding with a different cwd is a collision.
    let dest_dir = projects_root.join(session::project::encode_dir(target));
    if dest_dir == source_dir {
        let primary = Path::new(old_cwd);
        let same = primary == target || primary.canonicalize().is_ok_and(|p| p == target);
        if same {
            return Ok(Preflight::AlreadyThere {
                dir: target.to_path_buf(),
            });
        }
        bail!(
            "refusing the move: {} and the session's cwd {old_cwd} encode to the same project dir {}",
            target.display(),
            source_dir.display()
        );
    }

    let sessions_dir = live::sessions_dir(&claude_dir);
    if !sessions_dir.is_dir() {
        bail!(
            "cannot check for a running session: {} does not exist",
            sessions_dir.display()
        );
    }
    refuse_if_live(&claude_dir, id)?;

    let relocation = Relocation::new(id, &source_dir, old_cwd, target)?;
    for occupied in [relocation.dest_transcript(), relocation.dest_tree()] {
        if occupied.symlink_metadata().is_ok() {
            bail!("refusing the move: {} already exists", occupied.display());
        }
    }
    check_transcripts_parse(&relocation)?;

    let facts = sessions::destination_facts(db, id, target, cfg.repo_roots(), Timestamp::now())?;
    let scope_policy = session::ScopePolicy::new(cfg.repo_roots(), cfg.reposlugs_ptns());
    let work_remote_hosts = cfg.work_remote_hosts().to_vec();
    check_scope(
        db,
        id,
        target,
        &facts,
        &scope_policy,
        &mut HostPolicy::new(&work_remote_hosts),
    )?;

    Ok(Preflight::Ready(Box::new(Plan {
        relocation,
        old_cwd: old_cwd.to_string(),
        prior_transcript: rec.transcript_path.to_string_lossy().into_owned(),
        target: target.to_path_buf(),
        facts,
        claude_dir,
        staged: rec.staged_path.clone(),
        scope_policy,
        work_remote_hosts,
    })))
}

/// The scope gate as a refusal: `Err` carries the operator-facing reason. `Ok` carries the source
/// evidence the gate classified on, for the commit's compare-and-swap.
fn check_scope<R: HostResolver>(
    db: &Db,
    id: &str,
    target: &Path,
    facts: &DestFacts,
    scope_policy: &session::ScopePolicy,
    hosts: &mut HostPolicy<R>,
) -> Result<GateEvidence> {
    match sessions::scope_gate(db, id, target, facts, scope_policy, hosts)? {
        ScopeGate::Allowed { evidence, .. } => Ok(evidence),
        ScopeGate::Refused(refusal) => Err(eyre::eyre!("{refusal}")),
    }
}

/// `(projects root, claude dir)` from the row's project dir: the root is its parent and the claude
/// dir the root's parent. Never `session::paths::claude_projects_dir()`, which ignores
/// `CLAUDE_CONFIG_DIR`.
fn roots_of(source_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = source_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| eyre::eyre!("project dir {} has no projects root", source_dir.display()))?;
    let claude_dir = root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| eyre::eyre!("projects root {} has no claude dir", root.display()))?;
    Ok((root.to_path_buf(), claude_dir.to_path_buf()))
}

fn refuse_if_live(claude_dir: &Path, id: &str) -> Result<()> {
    match live::check(claude_dir, id) {
        LiveGuard::Clear => Ok(()),
        LiveGuard::Refused(reason) => Err(eyre::eyre!("refusing the move: {reason}")),
    }
}

/// The read-only malformed-line check: run the rewrite over the parent and every subagent
/// transcript and discard the bytes. A line containing `"cwd"` that does not parse refuses the move.
fn check_transcripts_parse(relocation: &Relocation) -> Result<()> {
    let rewrite = relocation.rewrite();
    check_parses(&relocation.source_transcript(), rewrite)?;
    let subagents = relocation.source_tree().join("subagents");
    let Ok(entries) = fs::read_dir(&subagents) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to list {}", subagents.display()))?
            .path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            check_parses(&path, rewrite)?;
        }
    }
    Ok(())
}

fn check_parses(path: &Path, rewrite: &Rewrite) -> Result<()> {
    // Before the read: `fs::read` on a FIFO blocks until a writer shows up.
    let meta = fs::symlink_metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("refusing the move: {} is not a regular file", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    rewrite_transcript(&bytes, rewrite)
        .with_context(|| format!("refusing the move: {} has a malformed line", path.display()))?;
    Ok(())
}

/// Prepare, re-check, commit, finish, staged refresh, verify.
fn execute(db: &Db, plan: Plan) -> Result<()> {
    let id = plan.relocation.session_id().to_string();
    let prepared = prepare(&plan.relocation)?;

    let evidence = match recheck(db, &prepared, &plan, &mut HostPolicy::new(&plan.work_remote_hosts)) {
        Ok(evidence) => evidence,
        Err(e) => return Err(abandon(db, prepared, &plan, e)),
    };

    let row = RelocateRow {
        cwd: plan.target.to_string_lossy().into_owned(),
        project_dir: plan.relocation.dest_dir().to_string_lossy().into_owned(),
        transcript_path: plan.relocation.dest_transcript().to_string_lossy().into_owned(),
        facts: plan.facts.clone(),
    };
    // The compare-and-swap covers the transcript AND every gate input, atomically: a reindex or an
    // override landing after the re-check fails the commit instead of slipping past the gate.
    if let Err(e) = db.relocate(&id, &plan.prior_transcript, Some(&evidence), &row) {
        return Err(abandon(db, prepared, &plan, e.wrap_err("catalog commit failed")));
    }

    // Past the commit: the catalog points at the target. Everything below warns.
    let finished = match finish(prepared) {
        Ok(finished) => Some(finished),
        Err(e) => {
            warn(&format!(
                "could not remove the source after the move (re-stat failed): {e:#}; the source still exists at {}",
                plan.relocation.source_transcript().display()
            ));
            None
        }
    };
    refresh_staged(&plan);
    verify(db, &id, &row, &plan);

    match finished {
        Some(Finished::SourceChanged { changed, source, dest }) => {
            bail!(
                "the source grew during the move (a live writer?), so both copies were kept: {} and {}; \
                 changed: {}. The catalog now points at {}",
                source.display(),
                dest.display(),
                changed
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                dest.display()
            );
        }
        Some(Finished::Removed { leftovers }) => {
            for leftover in &leftovers {
                warn(&format!(
                    "could not remove {}: {}",
                    leftover.path.display(),
                    leftover.error
                ));
            }
        }
        None => {}
    }
    println!("moved {id} {} -> {}", plan.old_cwd, plan.target.display());
    Ok(())
}

/// Step 3's re-check: the live guard again, the scope gate again, and the source unchanged since
/// the snapshot. The gate re-runs because a concurrent `session reindex` can rewrite the touch set
/// (`outcome_json`) it classified on; that gives a clean refusal in the common case. The evidence
/// it returns is what the commit's compare-and-swap holds the row to, which closes the
/// re-check -> commit gap.
fn recheck<R: HostResolver>(
    db: &Db,
    prepared: &Prepared,
    plan: &Plan,
    hosts: &mut HostPolicy<R>,
) -> Result<GateEvidence> {
    refuse_if_live(&plan.claude_dir, plan.relocation.session_id())?;
    let evidence = check_scope(
        db,
        plan.relocation.session_id(),
        &plan.target,
        &plan.facts,
        &plan.scope_policy,
        hosts,
    )
    .wrap_err("the session's scope evidence changed during the move")?;
    let changed = prepared.changed_sources()?;
    if !changed.is_empty() {
        bail!(
            "refusing the move: the source changed while it was being copied: {}",
            changed
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(evidence)
}

/// Abort before the commit, folding a failed rollback into the error that caused it.
fn rollback(prepared: Prepared, cause: eyre::Report) -> eyre::Report {
    match prepared.abort() {
        Ok(()) => cause,
        Err(abort_err) => cause.wrap_err(format!("and the rollback also failed: {abort_err:#}")),
    }
}

fn warn(message: &str) {
    eprintln!("{} {message}", "warning:".yellow());
}

/// Step 7: `copy_if_newer` would skip the staged copy (the mtime is unchanged), so force-copy the
/// moved files over it. Layout mirrors `session::stage`: `<staged>/<id>.jsonl` and `<staged>/subagents/*`.
fn refresh_staged(plan: &Plan) {
    let Some(staged) = &plan.staged else { return };
    if !staged.is_dir() {
        warn(&format!(
            "the catalog names a staged copy at {} but it is not a directory; the staged copy was not refreshed",
            staged.display()
        ));
        return;
    }
    if let Err(e) = copy_staged(&plan.relocation, staged) {
        warn(&format!(
            "could not refresh the staged copy at {}: {e:#}",
            staged.display()
        ));
    }
}

fn copy_staged(relocation: &Relocation, staged: &Path) -> Result<()> {
    let id = relocation.session_id();
    overwrite(&relocation.dest_transcript(), &staged.join(format!("{id}.jsonl")))?;
    let subagents = relocation.dest_tree().join("subagents");
    let entries = match fs::read_dir(&subagents) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "failed to list {}; the staged subagents were not refreshed",
                    subagents.display()
                )
            });
        }
    };
    for entry in entries {
        let src = entry
            .with_context(|| format!("failed to list {}", subagents.display()))?
            .path();
        let Some(name) = src.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with(".jsonl") || name.ends_with(".meta.json") {
            overwrite(&src, &staged.join("subagents").join(name))?;
        }
    }
    Ok(())
}

fn overwrite(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let bytes = fs::read(src).with_context(|| format!("failed to read {}", src.display()))?;
    common::atomic::write_atomic(dst, &bytes)
}

/// Every failure after `prepare` and before the commit lands here: re-read the row, and remove the
/// prepared copies unless the catalog already names them ([`pre_commit_failure_step`]).
///
/// The per-session lock keeps a reindex from indexing the prepared copy while the move runs, so
/// `KeepBoth` should not happen; this is the defense in depth, on the re-check path and the commit
/// path alike.
fn abandon(db: &Db, prepared: Prepared, plan: &Plan, cause: eyre::Report) -> eyre::Report {
    let id = plan.relocation.session_id();
    let now = match db.get(id) {
        Ok(now) => now,
        Err(read_err) => {
            warn(&format!(
                "could not re-read the catalog row before rolling back: {read_err:#}"
            ));
            None
        }
    };
    let dest = plan.relocation.dest_transcript();
    match pre_commit_failure_step(now.as_ref(), &dest.to_string_lossy()) {
        PreCommitFailure::Rollback => rollback(prepared, cause),
        PreCommitFailure::KeepBoth => {
            // `prepared` is deliberately not aborted: the catalog references the destination
            // copy, so deleting it would leave the row dangling.
            let source = plan.relocation.source_transcript();
            cause.wrap_err(format!(
                "the move failed before its commit, but the catalog already points at the prepared copy, \
                 so both copies were kept: {} and {}. The catalog points at {}",
                source.display(),
                dest.display(),
                dest.display()
            ))
        }
    }
}

/// What to do with the prepared copies when the move fails before its commit.
#[derive(Debug, PartialEq, Eq)]
enum PreCommitFailure {
    /// The row does not name the destination: remove the prepared copies.
    Rollback,
    /// The row already names the prepared copy (a reindex indexed it): deleting it would leave the
    /// catalog pointing at nothing, so both copies stay.
    KeepBoth,
}

/// The decision after a pre-commit failure, pure: only a row that now names this move's
/// destination transcript keeps the prepared copies. An absent or unreadable row rolls back.
fn pre_commit_failure_step(now: Option<&SessionRecord>, dest_transcript: &str) -> PreCommitFailure {
    match now {
        Some(now) if now.transcript_path.to_string_lossy() == dest_transcript => PreCommitFailure::KeepBoth,
        _ => PreCommitFailure::Rollback,
    }
}

/// What step 8 found on re-reading the row.
#[derive(Debug, PartialEq, Eq)]
enum VerifyStep {
    /// The row says what the commit wrote.
    Holds,
    /// The row still belongs to this move (its `transcript_path` is this move's source or
    /// destination) but a racing reindex changed it: re-apply the commit against `expected`.
    Reapply { expected: String },
    /// The row's `transcript_path` is neither this move's source nor its destination: another
    /// writer moved it, and its answer stands.
    Superseded { transcript: PathBuf },
}

/// Step 8's decision, pure. Ownership first: only a row that still names this move's source or
/// destination transcript is this move's to re-apply.
fn verify_step(now: &SessionRecord, row: &RelocateRow, source_transcript: &str, want_repo: Option<&str>) -> VerifyStep {
    let transcript = now.transcript_path.to_string_lossy();
    if transcript != row.transcript_path && transcript != source_transcript {
        return VerifyStep::Superseded {
            transcript: now.transcript_path.clone(),
        };
    }
    let drifted = transcript != row.transcript_path
        || now.cwd.as_deref() != Some(row.cwd.as_str())
        || now.project_dir != row.project_dir
        || now.repo.as_deref() != want_repo;
    if drifted {
        VerifyStep::Reapply {
            expected: transcript.into_owned(),
        }
    } else {
        VerifyStep::Holds
    }
}

/// Step 8: a reindex racing the move can write the old cwd or repo back. Re-read the row; on drift
/// re-apply the commit once and warn. A row another move has since taken is left alone.
fn verify(db: &Db, id: &str, row: &RelocateRow, plan: &Plan) {
    let now = match db.get(id) {
        Ok(Some(now)) => now,
        Ok(None) => {
            warn(&format!(
                "session {id} is no longer in the catalog; could not verify the move"
            ));
            return;
        }
        Err(e) => {
            warn(&format!("could not re-read the catalog row to verify the move: {e:#}"));
            return;
        }
    };
    let want_repo = plan.facts.resolved.as_ref().map(|r| r.repo.as_str());
    match verify_step(&now, row, &plan.prior_transcript, want_repo) {
        VerifyStep::Holds => {}
        VerifyStep::Superseded { transcript } => warn(&format!(
            "another writer moved session {id} after this move committed; the catalog now points at {} and \
             was left as is",
            transcript.display()
        )),
        // No evidence check: the re-apply exists to undo a reindex that rewrote `repo` after the
        // commit, and the gate already held at the commit.
        VerifyStep::Reapply { expected } => match db.relocate(id, &expected, None, row) {
            Ok(()) => warn("a concurrent reindex overwrote the moved row; re-applied it once"),
            Err(e) => warn(&format!(
                "a concurrent reindex overwrote the moved row and re-applying it failed: {e:#}"
            )),
        },
    }
}

#[cfg(test)]
mod tests;
