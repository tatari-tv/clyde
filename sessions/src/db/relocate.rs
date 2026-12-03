//! The catalog commit of `clyde session move`: one transaction that points a row at its new home.
//!
//! Split out of `db.rs` for file-size discipline, mirroring `repo`/`routing`'s own-concern-per-file
//! shape. Design: `docs/plan/2026-12-02-clyde-session-move.md` (Data Model, Relocation order step 4).

use eyre::{Result, bail};
use log::debug;
use rusqlite::params;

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

impl Db {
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
    pub fn relocate(&self, session_id: &str, expected_transcript: &str, row: &RelocateRow) -> Result<()> {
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
        let n = tx.execute(
            "UPDATE sessions SET cwd = ?2, project_dir = ?3, transcript_path = ?4, archived = 0, \
             repo = ?5, repo_source = ?6, repo_rank = ?7, repo_probe = ?8, repo_host = ?9, \
             repo_host_slug = ?10 WHERE session_id = ?1 AND transcript_path = ?11",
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
            ],
        )?;
        if n != 1 {
            bail!(
                "relocate: session {session_id} with transcript_path {expected_transcript} matched {n} catalog \
                 rows, expected exactly 1 (absent, or another writer moved it); nothing written"
            );
        }
        tx.commit()?;
        debug!("Db::relocate: session_id={session_id} committed");
        Ok(())
    }
}

#[cfg(test)]
mod tests;
