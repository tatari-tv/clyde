//! Schema v11's parse-derived columns: the `(modified, parse_version)` skip key that decides whether
//! a row needs them, and the narrow trigger-suppressed batch write that fills them.
//!
//! Split out of `db.rs` for file-size discipline, mirroring `catalog`/`query`/`repo`'s
//! own-concern-per-file shape. `activity_at` itself is READ through `COLS` and `map_record` in the
//! parent (it is part of every `SessionRecord`), and consulted through
//! `SessionRecord::dormancy_at`; what lives here is the write side.

use std::collections::HashMap;

use common::time::TimestampExt;
use eyre::Result;
use jiff::Timestamp;
use log::{debug, trace};
use rusqlite::{OptionalExtension, params};

use super::{Db, parse_dt, without_revision_trigger};

/// The incremental-reindex skip key stored on a catalog row, as read by [`Db::skip_key_of`]. A struct
/// rather than a tuple so the two `Option`s can never be swapped at a call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkipKey {
    /// The stored transcript mtime. `None` only when the stored value is unparseable (which
    /// `parse_dt` warns about); such a row can never match the parsed mtime, so it re-upserts through
    /// the content arm rather than being skipped on a corrupt comparison.
    pub modified: Option<Timestamp>,
    /// The `session::PARSE_VERSION` the row's parse-derived columns were written at. `None` for a row
    /// written before schema v11, which makes it a backfill candidate exactly once.
    pub parse_version: Option<i64>,
}

impl SkipKey {
    /// True when a transcript whose files stat to `modified` needs no work at all: same mtime AND
    /// parse-derived columns at the current `session::PARSE_VERSION`. The single predicate behind
    /// both [`Db::upsert_session`]'s `SkippedUnchanged` arm and the reindex's pre-parse skip, so the
    /// two can never disagree about which sessions are unchanged.
    pub fn is_unchanged(&self, modified: Timestamp) -> bool {
        self.modified == Some(modified) && self.parse_version == Some(session::PARSE_VERSION)
    }
}

/// What the reindex needs about an already-cataloged session to decide, BEFORE parsing its
/// transcript, whether it changed, and to run the repo chain for it when it did not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedRow {
    pub skip_key: SkipKey,
    /// The stored cwd, the repo chain's input for a session whose transcript is not re-parsed.
    pub cwd: Option<String>,
}

impl Db {
    /// Every cataloged session's skip key and cwd, keyed by session id, in one query. The reindex
    /// reads this once instead of calling [`Self::skip_key_of`] per session, so it can skip the
    /// transcript parse for every unchanged session.
    pub fn indexed_rows(&self) -> Result<HashMap<String, IndexedRow>> {
        debug!("Db::indexed_rows");
        let mut stmt = self
            .conn
            .prepare("SELECT session_id, modified, parse_version, cwd FROM sessions")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let indexed: HashMap<String, IndexedRow> = rows
            .into_iter()
            .map(|(session_id, modified, parse_version, cwd)| {
                let skip_key = SkipKey {
                    modified: parse_dt(&modified),
                    parse_version,
                };
                (session_id, IndexedRow { skip_key, cwd })
            })
            .collect();
        debug!("Db::indexed_rows: rows={}", indexed.len());
        Ok(indexed)
    }

    /// Open one transaction for a run of per-session writes. The reindex's repo-chain loop issues
    /// several small statements per session across thousands of sessions; committing them once
    /// instead of one autocommit each keeps the MCP startup reindex fast. Dropping the guard without
    /// `commit` rolls everything back, and the reindex is idempotent, so a failed pass loses nothing.
    pub fn begin_batch(&self) -> Result<rusqlite::Transaction<'_>> {
        debug!("Db::begin_batch");
        Ok(self.conn.unchecked_transaction()?)
    }
    /// The stored incremental-skip key for a session, or `None` when the session is not in the catalog
    /// at all.
    ///
    /// Named for what it IS rather than for one of its columns. It was `modified_of` while `modified`
    /// was the whole skip key; returning the pair under that name would be an identifier that says one
    /// thing and means another (house rule: names tell the truth).
    pub fn skip_key_of(&self, session_id: &str) -> Result<Option<SkipKey>> {
        let row: Option<(String, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT modified, parse_version FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(modified, parse_version)| SkipKey {
            modified: parse_dt(&modified),
            parse_version,
        }))
    }

    /// Fill the schema-v11 parse-derived columns (`activity_at`, `parse_version`) for rows whose
    /// transcript is byte-identical, WITHOUT advancing `updated_at`. The v11 backfill's only write.
    ///
    /// Mirrors [`Db::set_efficiency_many`] exactly, and the mirroring is the point on both axes:
    ///
    /// 1. **It is not the content UPDATE arm.** That arm NULLs `efficiency_json` and its three indexed
    ///    scalars, so a whole-catalog backfill through it would force a full efficiency recompute --
    ///    which DOES re-read every transcript. This write touches two columns and nothing else.
    /// 2. **The trigger sandwich is per BATCH, never per row.** `sessions_updated_at_update` fires on
    ///    any UPDATE leaving `updated_at` untouched, so a bare backfill would bump every row's export
    ///    revision and make every `session export --cursor` consumer re-fetch the whole catalog.
    ///    Suppressing that requires dropping the trigger, and the DROP is only safe because this one
    ///    `unchecked_transaction` rolls back and restores it on any error. A per-row sandwich inside
    ///    `Db::upsert_session` (which runs bare `conn.execute` with NO transaction) would do one
    ///    DROP/CREATE pair per session against a DB the MCP server reads concurrently and, far worse,
    ///    would leave the trigger PERMANENTLY dropped if the process died between the two -- freezing
    ///    `export_meta.revision` forever, so no consumer ever sees another change. That is strictly
    ///    worse than the mass re-fetch the suppression exists to prevent.
    ///
    /// `activity_at` may legitimately be `None` (a transcript with no parseable `timestamp` on any
    /// record); `parse_version` is written regardless, which is what terminates the backfill for those
    /// rows. Returns the number of rows actually updated. Empty `writes` is a no-op.
    ///
    /// `title` rides the same write, added at `PARSE_VERSION` 2. It is parse-derived exactly like
    /// `activity_at` -- a pure function of the transcript, re-derived by the same parse that already
    /// happened -- so it belongs in this narrow write and not in the content arm. Because `title` is
    /// ALSO in the high-signal FTS index, and `sessions_fts` is a standalone FTS5 table maintained by
    /// explicit writes rather than by triggers, the row's FTS title is updated in the same transaction.
    /// Skipping that would leave search matching the old 2,000-character title while every display
    /// surface showed the new one.
    ///
    /// `first_prompt` rides the same write, added at `PARSE_VERSION` 3 (a hand-back's text comes from
    /// its `origin`, and a peer record no longer sets it). It is not in `sessions_fts`, so the column is
    /// all there is to update.
    ///
    /// Every row write is guarded by `AND modified = ?`: the batch runs after the reindex batch has
    /// committed, so a transcript that changed in between has a newer `modified` on its row, written by
    /// the content path from the newer parse. Such a row updates nothing here (fail closed), and its
    /// FTS title is left alone with it. The returned count counts only rows the guard let through.
    pub fn set_parse_derived_many(&self, writes: &[ParseDerivedWrite]) -> Result<usize> {
        debug!("Db::set_parse_derived_many: writes={}", writes.len());
        if writes.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        let written = without_revision_trigger(&tx, "set_parse_derived", || {
            let mut written = 0usize;
            for w in writes {
                let n = tx.execute(
                    "UPDATE sessions SET activity_at=?2, title=?3, \
                     first_prompt=CASE WHEN archived=0 THEN ?4 ELSE first_prompt END, parse_version=?5 \
                     WHERE session_id=?1 AND modified=?6",
                    params![
                        w.session_id,
                        w.activity_at.map(|d| d.to_rfc3339()),
                        w.title,
                        w.first_prompt,
                        session::PARSE_VERSION,
                        w.modified.to_rfc3339(),
                    ],
                )?;
                written += n;
                if n == 0 {
                    debug!(
                        "Db::set_parse_derived_many: session_id={} skipped, row gone or modified moved",
                        w.session_id
                    );
                    continue;
                }
                // Keep the FTS title in step with the column, in this same transaction. Scoped by
                // the session's rowid via a subquery rather than a separate SELECT, so a row that
                // vanished between the two statements updates nothing instead of the wrong rowid.
                tx.execute(
                    "UPDATE sessions_fts SET title=?2 \
                     WHERE rowid = (SELECT id FROM sessions WHERE session_id=?1)",
                    params![w.session_id, w.title.as_deref().unwrap_or("")],
                )?;
                trace!("Db::set_parse_derived_many: session_id={} rows={n}", w.session_id);
            }
            Ok(written)
        })?;
        tx.commit()?;
        debug!("Db::set_parse_derived_many: backfilled {written} rows (updated_at unchanged)");
        Ok(written)
    }

    /// Replace a session's body search row, keyed by session id, for the `PARSE_VERSION` backfill.
    ///
    /// The reindex calls this inline in its [`super::Upsert::Backfilled`] arm, inside the reindex batch
    /// transaction, so no parsed body outlives its own iteration. `sessions_body_fts` carries no
    /// trigger (only `sessions` does), so this write cannot move the export revision and needs no
    /// suppression. Archived rows are left alone: the reindex never re-parses their full layout, so a
    /// backfill reaching one may hold only part of its transcript. Returns `false` when no live row
    /// with that id exists.
    pub(crate) fn rebuild_body_fts_of(&self, session_id: &str, body: &str) -> Result<bool> {
        trace!("Db::rebuild_body_fts_of: session_id={session_id} chars={}", body.len());
        let id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM sessions WHERE session_id = ?1 AND archived = 0",
                params![session_id],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => {
                self.rebuild_body_fts(id, body)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

/// One row's worth of parse-derived columns for [`Db::set_parse_derived_many`].
///
/// A struct rather than a tuple: the payload is an id plus an `Option<DateTime>` plus an
/// `Option<String>`, and a positional call site is exactly where the last two get transposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseDerivedWrite {
    pub session_id: String,
    /// MAX message timestamp, or `None` when no record carried a parseable `timestamp`.
    pub activity_at: Option<Timestamp>,
    /// The re-derived display title (`session::ParsedSession::title`), or `None` when the session has
    /// no titleable source at all.
    pub title: Option<String>,
    /// The re-derived `session::ParsedSession::first_prompt`, already capped by the parse.
    pub first_prompt: Option<String>,
    /// The parsed transcript mtime the values above were derived from, stored exactly as
    /// `Db::upsert_session` stores `modified`. The write applies only while the row still carries it.
    pub modified: Timestamp,
}
