//! The catalog commit of `clyde session move`: one transaction that points a row at its new home.
//!
//! Split out of `db.rs` for file-size discipline, mirroring `repo`/`routing`'s own-concern-per-file
//! shape. Design: `docs/plan/2026-12-02-clyde-session-move.md` (Data Model, Relocation order step 4).

use eyre::{Result, bail};
use log::debug;
use rusqlite::{OptionalExtension, params};

use super::Db;
use crate::index::DestFacts;

/// The rank `repo_rank` holds when no rule resolved a repo: the schema default.
const UNRESOLVED_RANK: i64 = 99;

/// Everything [`Db::relocate`] writes: where the session now lives, and the destination's repo and
/// routing facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocateRow {
    /// The new primary cwd (the canonical `--to`).
    pub cwd: String,
    /// `<projects>/<enc(cwd)>`.
    pub project_dir: String,
    /// `<project_dir>/<id>.jsonl`.
    pub transcript_path: String,
    /// What `crate::index::destination_facts` observed at `cwd`, the same value the scope gate
    /// classified.
    pub facts: DestFacts,
}

/// The `sessions` row columns the scope gate classifies the source on, exactly as stored. The
/// gate reads them in one query and [`Db::relocate`] compares every one of them inside its
/// transaction, so a write that lands between the gate and the commit (a concurrent `session
/// reindex` rewriting `outcome_json` or `repo`, an operator setting `scope_override`) fails the
/// commit instead of moving the session on evidence the gate never saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateEvidence {
    pub cwd: Option<String>,
    pub repo: Option<String>,
    pub repo_source: Option<String>,
    pub outcome_json: Option<String>,
    pub repo_probe: Option<String>,
    pub repo_host: Option<String>,
    pub repo_host_slug: Option<String>,
    pub scope_override: Option<String>,
}

impl Db {
    /// The gate's inputs for `session_id` in ONE read, or `None` when the row is absent.
    pub fn gate_evidence(&self, session_id: &str) -> Result<Option<GateEvidence>> {
        let evidence = self
            .conn
            .query_row(
                "SELECT cwd, repo, repo_source, outcome_json, repo_probe, repo_host, repo_host_slug, \
                 scope_override FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| {
                    Ok(GateEvidence {
                        cwd: r.get(0)?,
                        repo: r.get(1)?,
                        repo_source: r.get(2)?,
                        outcome_json: r.get(3)?,
                        repo_probe: r.get(4)?,
                        repo_host: r.get(5)?,
                        repo_host_slug: r.get(6)?,
                        scope_override: r.get(7)?,
                    })
                },
            )
            .optional()?;
        debug!(
            "Db::gate_evidence: session_id={session_id} present={}",
            evidence.is_some()
        );
        Ok(evidence)
    }

    /// Point `session_id`'s row at its relocated transcript, in ONE transaction: `cwd`,
    /// `project_dir`, `transcript_path`, `archived = 0`, and the destination's `repo`,
    /// `repo_source`, `repo_rank`, `repo_probe`, `repo_host`, `repo_host_slug`.
    ///
    /// **The repo facts are REPLACED, not upgraded.** [`Db::upsert_repo`] writes only on a strictly
    /// better rank, so routing the move through it would keep the OLD cwd's repo whenever that one
    /// was found by a better rule (a git origin beats a path guess). The old facts describe a
    /// directory this session no longer lives in. The same goes for `repo_probe`, which
    /// `Db::record_probe` never clears: the recorded negative was an observation about the old cwd.
    ///
    /// **Not written:** `modified` (the move keeps the file mtime, so the next reindex skips the row
    /// as unchanged against a row that already names the new path), and `scope`, `scope_override`,
    /// `enriched_modified`, tags, summary, efficiency, all of which describe content the move does
    /// not change. The scope gate proved the scope is unchanged before this runs.
    ///
    /// This is the move's single point of no return. An absent row is an error, not a no-op: the
    /// caller resolved the id before preparing any files, so a row gone by now must stop the move
    /// while it can still roll back.
    ///
    /// **A compare-and-swap on `transcript_path`.** The row is written only while its
    /// `transcript_path` still equals `expected_transcript`, the value the caller read before it
    /// prepared any files. A concurrent move of the same id that committed first has changed it, so
    /// this one matches 0 rows, writes nothing, and errors, which rolls its files back instead of
    /// overwriting the winner's row.
    ///
    /// **And on the scope gate's inputs**, when `expected_evidence` is given: every [`GateEvidence`]
    /// column must still hold the value the gate classified on (NULL-safe `IS`), checked in the same
    /// statement as the write. A mismatch matches 0 rows and errors like a lost CAS. The move's
    /// commit always passes it; step 8's re-apply passes `None`, because it runs after the commit
    /// precisely to undo a reindex that rewrote `repo`.
    pub fn relocate(
        &self,
        session_id: &str,
        expected_transcript: &str,
        expected_evidence: Option<&GateEvidence>,
        row: &RelocateRow,
    ) -> Result<()> {
        let facts = &row.facts;
        let (repo, repo_source, repo_rank) = match &facts.resolved {
            Some(resolved) => (
                Some(resolved.repo.as_str()),
                Some(resolved.source.as_str()),
                resolved.source.rank(),
            ),
            None => (None, None, UNRESOLVED_RANK),
        };
        debug!(
            "Db::relocate: session_id={session_id} expected_transcript={expected_transcript} cwd={} \
             project_dir={} repo={repo:?} rank={repo_rank} probe={:?} host={:?} slug={:?}",
            row.cwd, row.project_dir, facts.repo_probe, facts.repo_host, facts.repo_host_slug
        );
        let tx = self.conn.unchecked_transaction()?;
        let gate = expected_evidence.is_some();
        let e = expected_evidence;
        let n = tx.execute(
            "UPDATE sessions SET cwd = ?2, project_dir = ?3, transcript_path = ?4, archived = 0, \
             repo = ?5, repo_source = ?6, repo_rank = ?7, repo_probe = ?8, repo_host = ?9, \
             repo_host_slug = ?10 WHERE session_id = ?1 AND transcript_path = ?11 \
             AND (NOT ?12 OR (cwd IS ?13 AND repo IS ?14 AND repo_source IS ?15 AND outcome_json IS ?16 \
             AND repo_probe IS ?17 AND repo_host IS ?18 AND repo_host_slug IS ?19 AND scope_override IS ?20))",
            params![
                session_id,
                row.cwd,
                row.project_dir,
                row.transcript_path,
                repo,
                repo_source,
                repo_rank,
                facts.repo_probe,
                facts.repo_host,
                facts.repo_host_slug,
                expected_transcript,
                gate,
                e.and_then(|e| e.cwd.as_deref()),
                e.and_then(|e| e.repo.as_deref()),
                e.and_then(|e| e.repo_source.as_deref()),
                e.and_then(|e| e.outcome_json.as_deref()),
                e.and_then(|e| e.repo_probe.as_deref()),
                e.and_then(|e| e.repo_host.as_deref()),
                e.and_then(|e| e.repo_host_slug.as_deref()),
                e.and_then(|e| e.scope_override.as_deref()),
            ],
        )?;
        if n != 1 {
            bail!(
                "relocate: session {session_id} with transcript_path {expected_transcript} matched {n} catalog \
                 rows, expected exactly 1 (absent, another writer moved it, or its scope evidence changed \
                 since the gate); nothing written"
            );
        }
        tx.commit()?;
        debug!("Db::relocate: session_id={session_id} committed");
        Ok(())
    }
}

#[cfg(test)]
mod tests;
