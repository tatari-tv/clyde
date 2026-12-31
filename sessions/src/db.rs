//! The `sessions.db` SQLite store: schema, PRAGMA discipline, upsert, and queries.
//!
//! DB discipline mirrors second-brain (`borg::receipts`): WAL, `synchronous=NORMAL`,
//! `busy_timeout`, `foreign_keys=ON`, schema versioned via `PRAGMA user_version` with the
//! migration + version-bump in one transaction. The store is fully rebuildable from the JSONL
//! source, so corruption recovery is "delete the file and reindex".
//!
//! Two FTS5 tables back the Retrieval Decision: `sessions_fts` is the high-signal projection
//! (title + tags + summary) used for ranking; `sessions_body_fts` indexes transcript text for
//! content recall. Both are keyed by `rowid = sessions.id` and rebuilt in lockstep with the row.

use std::path::{Path, PathBuf};

use common::time::{TimestampExt, parse_rfc3339};
use eyre::{Context, Result};
use jiff::Timestamp;
use log::{debug, trace, warn};
use rusqlite::{Connection, OptionalExtension, params};
use session::ParsedSession;

use crate::model::{
    EfficiencyCandidate, Fallback, Filters, MatchSource, SearchHit, SearchResults, SessionRecord, SortBy, Unenriched,
};

/// Bumped whenever the schema changes; drives `PRAGMA user_version` migrations.
/// v2 added `staged_path` (Phase 1.5 transcript staging).
/// v3 added the Phase 2 enrichment state (`scope`, `enriched_at`, …).
/// v4 added `tags_source` so manual-tag preservation tracks ownership, not enrichment state.
/// v5 added `updated_at`: an opaque monotonic revision assigned by DB triggers (never a timestamp),
///    plus the one-row `export_meta` counter that sources it, so `session export --cursor` is
///    correct by construction -- every write to a `sessions` row advances the cursor structurally.
/// v6 added the efficiency annotation: `efficiency_json` (the full nested `SessionEfficiency` blob)
///    plus flat indexed scalars (`cache_read_share`, `tool_errors`, `cost_usd`) for ranking/filtering
///    without parsing JSON per row. Writing efficiency is a derived READ-side annotation, so it must
///    NOT advance `updated_at` (see [`Db::set_efficiency_many`]).
/// v7 added NO columns: it INVALIDATES the v6 efficiency annotation (NULLs the four columns) so the
///    corrected named-subagent type-recovery logic recomputes it. A recompute-only migration -- the
///    on-disk shape is unchanged; only the stored derived values were stale (see
///    [`migrate_v7_reset_efficiency`]).
/// v8 added `outcome_json` (the per-session `Outcomes` blob relocated from `report/src/outcome.rs`
///    into the catalog reindex path) AND extended the efficiency shape with per-model `TokenTotals`
///    (`efficiency::RawCounters::by_model`). One migration, one reindex: it adds the `outcome_json`
///    column and INVALIDATES the v6/v7 efficiency annotation (NULLs `efficiency_json` + the three
///    scalars + `outcome_json`) so the next `reindex_efficiency` pass repopulates BOTH per-model
///    tokens and outcomes. Like v7, cursor-neutral (see [`migrate_v8_extend_efficiency`]).
/// v10 added persisted repo attribution: `repo`/`repo_source`/`repo_rank` on `sessions`, written
///    upgrade-only (strictly-improving `repo_rank`, never `COALESCE`) by `db::repo::Db::upsert_repo`
///    from the `common::repo` four-rule chain, plus the `repo_paths` learned-path map (rule 2's
///    backing store, latest-observation-wins via `db::repo::Db::record_repo_path`) -- see
///    [`migrate::migrate_v10_repo`] and `docs/design/2026-07-26-report-story-fidelity.md`. The SAME
///    migration also INVALIDATES the efficiency + outcome blobs (NULLs `efficiency_json`, the three
///    scalars, and `outcome_json`) so the next `reindex_efficiency` pass computes
///    `Outcomes::repos_touched`, rule 3's input, which the v8/v9 blobs do not carry.
/// v11 added `activity_at` (MAX message timestamp, real activity time) and `parse_version` (the gate
///    that self-drains its backfill). Dormancy measures from `activity_at` via
///    [`SessionRecord::dormancy_at`] instead of the filesystem `modified`, which a Syncthing sync, a
///    restore, or a `cp -r` resets wholesale -- silently suppressing the staging sweep. Column-add
///    only: NO efficiency/outcome invalidation, because nothing about those blobs changed. See
///    [`migrate::migrate_v11_activity`] and `docs/design/2026-07-31-close-the-open-register.md`.
/// v12 added `scope_version`: the classifier version a row's stored `scope` was decided at, so
///    `Db::enrich_candidates` can re-offer a row it already recorded `skipped-personal` when the
///    classifier widens (`session::SCOPE_VERSION`). Its own step rather than an addition to v11's,
///    because [`migrate::migrate`] returns early once `user_version >= SCHEMA_VERSION`: a column
///    appended to an already-applied step is never created on a host that ran the earlier version.
///    See [`migrate::migrate_v12_scope`].
/// v13 added the six columns the routing gate needs to STOP TRUSTING a live probe blindly:
///    `repo_host` (the host an origin URL came from, so a later host-policy change can be applied
///    without a live reprobe), `repo_probe` (the last CONCLUSIVE probe outcome and when, which is
///    the NEGATIVE evidence that separates the Problem 1 leak from an ordinary first index), and
///    four `scope_override*` columns (the operator escape hatch plus its audit trail: reason, actor
///    as `$USER@host`, and timestamp). Column-add only, and deliberately NO BACKFILL for any of
///    them: a backfill would have to probe LIVE, which is the retro-observation defect they exist to
///    close. See [`migrate::migrate_v13_routing`] and
///    `docs/design/2026-07-31-attribution-and-routing.md`.
/// v14 added `scope_policy` (the `session::ScopePolicy::fingerprint` a row's stored `scope` was
///    decided under, so a `reposlugs-ptns` or `repo-roots` change re-offers the `skipped-personal`
///    rows it could reach with no `SCOPE_VERSION` bump) and `repo_host_slug` (the rule-1 slug the
///    stored `repo_host` was observed with, so a checkout re-pointed at another repo on the same host
///    stops inheriting the old slug's authority). Column-add only, no backfill. See
///    [`migrate::migrate_v14_scope_policy`] and `docs/design/2026-09-27-reposlugs-ptns-from-config.md`.
/// v15 added NO columns and rewrites NO rows: the efficiency blob grew per-day per-model buckets
///    (`efficiency::RawCounters::by_day`), and instead of blanket-NULLing every blob (which would drop
///    a row whose transcript bytes are gone out of every report), the backfill predicate itself
///    widened to read the blob ([`Db::sessions_missing_efficiency`]): a row whose blob lacks
///    `by-day` is offered for recompute, and keeps its old blob when no recompute can succeed. The
///    version bump exists for `snapshot_before_v15`, the pre-change copy. See
///    `docs/design/2026-10-10-report-html-dashboard.md`.
/// v16 is v15's shape again: NO columns, NO rewritten rows. The efficiency blob grew the per-call
///    maps (`efficiency::RawCounters::skill_calls` / `mcp_calls`), and the backfill predicate widened
///    once more: a row whose blob lacks `skill-calls` is offered for recompute, so every row with
///    bytes is recomputed once and one with no bytes keeps its stored accounting. The version bump
///    exists for `snapshot_before_v16`. See `docs/design/2026-10-11-report-workload-calls.md`.
const SCHEMA_VERSION: i64 = 16;
/// Per-connection busy timeout: wait rather than instantly erroring on a concurrent writer.
const BUSY_TIMEOUT_MS: i64 = 5_000;
/// Default cap on `search` results when the caller does not specify one.
const DEFAULT_SEARCH_LIMIT: usize = 50;
/// Hard cap on `search` results honored by [`Db::search`] for EVERY caller. The MCP request layer
/// clamps its `u32` limit to this same value (`mcp::tools::SEARCH_LIMIT_MAX` derives from this
/// const), but the CLI (`clyde session search`) forwards `--limit` straight through, so the cap is
/// enforced here at the shared chokepoint. Bounding `limit` also bounds the body re-rank pool
/// (`RERANK_POOL_FACTOR * limit`) and therefore the `rowid IN (...)` coverage bind list, keeping it
/// well under SQLite's host-parameter cap (`SQLITE_MAX_VARIABLE_NUMBER`, 32,766 on 3.32+).
pub(crate) const SEARCH_LIMIT_MAX: usize = 100;
/// Total-response char cap for a `search` result. Even at `SEARCH_LIMIT_MAX` (100) hits, each hit
/// carries a full `SessionRecord` (including the up-to-2,000-char `first_prompt`) plus a snippet, so
/// an uncapped response can approach ~100k tokens and blow the MCP tool-result budget. When the
/// serialized response would exceed this, whole hits are dropped from the END of the list (the
/// snippet's own 24-token cap already bounds per-hit size) and `truncated` is set. Enforced in
/// [`Db::search`] -- the seam shared by the CLI (`clyde session search`) and the MCP tool -- so both
/// surfaces behave identically. (The sibling grep/read response caps live in `mcp::tools`, but those
/// responses are built only in the MCP layer; search's response is built here and consumed by both.)
const SEARCH_RESPONSE_MAX_CHARS: usize = 60_000;
/// Max tokens `snippet()` keeps around a match before truncating with an ellipsis. Bounds the
/// per-hit snippet size so `SEARCH_LIMIT_MAX` hits x snippet cannot blow the MCP response budget.
const SNIPPET_MAX_TOKENS: i32 = 24;
/// `snippet()` highlight markers wrapping the matched term(s) inside the excerpt.
const SNIPPET_HIGHLIGHT_START: &str = "**";
const SNIPPET_HIGHLIGHT_END: &str = "**";
/// `snippet()` ellipsis marking elided text around the excerpt.
const SNIPPET_ELLIPSIS: &str = "...";
/// Body-tier re-rank candidate pool: overfetch `max(RERANK_POOL_FACTOR * limit, RERANK_POOL_MIN)`
/// body rows before the Rust-side weighted-RRF re-rank, then trim to `limit`. The SQL
/// `ORDER BY score ... LIMIT` truncates by RAW bm25 -- which would hide exactly the sessions the
/// re-rank exists to rescue (a long all-terms deep-dive whose bm25 loses to a short term-repeater).
/// Overfetching a bounded pool first is what lets the fusion see those sessions.
const RERANK_POOL_MIN: usize = 200;
const RERANK_POOL_FACTOR: usize = 10;
/// Weighted Reciprocal Rank Fusion for the body tier (the proven in-house mechanism: the oracle MCP
/// fuses BM25 + vector via RRF). `score = W_REL/(K + rank_bm25) + W_MSGS/(K + rank_n_msgs) +
/// W_REC/(K + rank_recency)`, higher is better. Fusion is scale-free -- each session contributes its
/// RANK per axis, never its magnitude -- so a 1000-msg session cannot swamp relevance the way a
/// value blend can. `K` is the standard RRF damping constant. `W_REL` dominates (relevance is the
/// point), `W_MSGS` is the popularity signal, and `W_REC` is deliberately smallest: agents
/// frequently hunt OLD sessions, so recency is a tiebreaker, never a driver.
const RRF_K: f64 = 60.0;
const RRF_W_REL: f64 = 2.0;
const RRF_W_MSGS: f64 = 1.0;
const RRF_W_REC: f64 = 0.5;

const SCHEMA_SQL: &str = "\
CREATE TABLE IF NOT EXISTS sessions (
    id              INTEGER PRIMARY KEY,
    session_id      TEXT NOT NULL UNIQUE,
    cwd             TEXT,
    project_dir     TEXT NOT NULL,
    transcript_path TEXT NOT NULL,
    title           TEXT,
    first_prompt    TEXT,
    summary         TEXT,
    tags            TEXT NOT NULL DEFAULT '',
    git_branch      TEXT,
    model           TEXT,
    n_msgs          INTEGER NOT NULL DEFAULT 0,
    created         TEXT,
    modified        TEXT NOT NULL,
    cost            REAL,
    host            TEXT NOT NULL,
    archived        INTEGER NOT NULL DEFAULT 0,
    staged_path     TEXT,
    scope             TEXT,
    enriched_at       TEXT,
    enriched_modified TEXT,
    enrich_model      TEXT,
    prompt_version    INTEGER,
    enrich_status     TEXT,
    last_error        TEXT,
    attempts          INTEGER NOT NULL DEFAULT 0,
    redaction_count   INTEGER,
    tokens_in         INTEGER,
    tokens_out        INTEGER,
    tags_source       TEXT,
    updated_at        INTEGER NOT NULL DEFAULT 0,
    efficiency_json   TEXT,
    cache_read_share  REAL,
    tool_errors       INTEGER,
    cost_usd          REAL,
    outcome_json      TEXT,
    activity_at       TEXT,
    parse_version     INTEGER,
    scope_version     INTEGER,
    repo_host             TEXT,
    repo_probe            TEXT,
    scope_override        TEXT,
    scope_override_reason TEXT,
    scope_override_by     TEXT,
    scope_override_at     TEXT,
    scope_policy          TEXT,
    repo_host_slug        TEXT
);
CREATE INDEX IF NOT EXISTS idx_sessions_modified ON sessions(modified);
CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(title, tags, summary);
CREATE VIRTUAL TABLE IF NOT EXISTS sessions_body_fts USING fts5(body);
";

/// Schema v5 revision-cursor triggers. Created LAST in [`migrate_v5_cursor`] (after the backfill),
/// so the bulk backfill never fires them. Each trigger consumes the next value from the one-row
/// `export_meta` counter and stamps it on the affected row, making the `updated_at` revision
/// strictly increasing per write -- no timestamp ties, safe `--limit` paging by construction.
///
/// The UPDATE trigger carries the recursion guard `WHEN NEW.updated_at IS OLD.updated_at`: a normal
/// write leaves `updated_at` untouched (guard true -> fire), and the trigger's OWN write changes it
/// (guard false -> no re-fire). This is correct whether `recursive_triggers` is off (clyde's
/// default; the inner write never re-fires anyway) or on (the guard is what prevents the otherwise
/// unbounded recursion / hard error). The INSERT trigger needs no guard: its body only UPDATEs, so
/// it can never re-fire the INSERT trigger, and the UPDATE trigger's guard blocks the cross-fire.
const V5_TRIGGERS_SQL: &str = "\
CREATE TRIGGER IF NOT EXISTS sessions_updated_at_insert
AFTER INSERT ON sessions
BEGIN
    UPDATE export_meta SET revision = revision + 1 WHERE id = 0;
    UPDATE sessions SET updated_at = (SELECT revision FROM export_meta WHERE id = 0) WHERE id = NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS sessions_updated_at_update
AFTER UPDATE ON sessions
WHEN NEW.updated_at IS OLD.updated_at
BEGIN
    UPDATE export_meta SET revision = revision + 1 WHERE id = 0;
    UPDATE sessions SET updated_at = (SELECT revision FROM export_meta WHERE id = 0) WHERE id = NEW.id;
END;
";

/// Column list (table alias `s`) shared by every record-returning query so the row mapper
/// stays in sync with one source of truth.
///
/// **Appending here is a FOUR-site edit.** [`map_record`] consumes this prefix by index, and TWO
/// queries append their own columns AFTER it and hard-code the trailing indices:
/// [`Db::catalog`] -> `map_catalog_entry` (`db/catalog.rs`) and [`Db::search_table`]'s
/// `score`/`snippet`. New columns go at the END (the v10 precedent: appended so prior indices stay
/// stable) and both trailing index sets are bumped in the SAME commit. `search_table` fails loudly on
/// a mismatch (`row.get::<f64>` on a TEXT/NULL column errors); the catalog path is the silent one,
/// because its trailing columns are all `Option<String>` and a shift still type-checks.
const COLS: &str = "s.id, s.session_id, s.cwd, s.project_dir, s.transcript_path, s.title, \
     s.first_prompt, s.summary, s.tags, s.git_branch, s.model, s.n_msgs, s.created, s.modified, \
     s.cost, s.host, s.archived, s.staged_path, s.tags_source, s.repo, s.repo_source, s.activity_at";

/// Number of columns in [`COLS`]. Queries appending their own columns after the prefix start their
/// trailing indices here, so the two cannot drift out of step when `COLS` grows again.
pub(crate) const COLS_LEN: usize = 22;

/// Outcome of a single [`Db::upsert_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upsert {
    Inserted,
    Updated,
    SkippedUnchanged,
    /// The transcript is byte-identical but the row's parse-derived columns are stale
    /// (`parse_version` below `session::PARSE_VERSION`). `upsert_session` writes NOTHING for this
    /// case: the caller collects these and fills them through the narrow, trigger-suppressed
    /// [`Db::set_parse_derived_many`]. Routing them through the content UPDATE arm instead would NULL every
    /// efficiency blob and bump every row's export revision, neither of which a byte-identical
    /// transcript has earned.
    Backfilled,
}

/// The successful-enrichment payload [`Db::set_enrichment`] writes. `tags = None` preserves the
/// session's existing tags (the manual-tag default); `Some` replaces them.
pub struct EnrichSuccess<'a> {
    pub summary: &'a str,
    pub tags: Option<&'a [String]>,
    pub scope: &'a str,
    /// The session `modified` mtime this enrichment ran against (grown-since detection).
    pub enriched_modified: Timestamp,
    pub enrich_model: &'a str,
    pub prompt_version: i64,
    pub redaction_count: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// The [`session::ScopePolicy::fingerprint`] the `scope` was decided under (schema v14).
    pub scope_policy: &'a str,
}

/// One session's computed efficiency + outcomes, ready to persist (schema v6 efficiency, v8
/// outcomes). `efficiency_json` is the full nested `SessionEfficiency` blob (the `efficiency` crate
/// serializes it) and the three scalars are the SAME aggregate values, materialized for indexed
/// ranking; `outcome_json` is the per-session `Outcomes` blob (v8, relocated from `report::outcome`).
/// The caller pulls efficiency + its scalars from ONE computed struct so the scalars can never
/// diverge from the JSON, and both blobs are written together in one trigger-suppressed batch --
/// see [`Db::set_efficiency_many`].
pub struct EfficiencyWrite<'a> {
    pub session_id: &'a str,
    /// The full nested `SessionEfficiency` as kebab-case JSON.
    pub efficiency_json: &'a str,
    /// `aggregate.cache-read-share`; `None` (stored `NULL`) for a zero-token scope.
    pub cache_read_share: Option<f64>,
    /// `aggregate.raw.tool-errors`.
    pub tool_errors: i64,
    /// `aggregate.raw.cost-usd`.
    pub cost_usd: f64,
    /// The per-session `Outcomes` as kebab-case JSON (v8). An all-empty object for a session with no
    /// observed outcome (a stored, non-NULL value, distinct from NULL = "not yet reindexed"), so it
    /// is written for every reindexed session alongside `efficiency_json`.
    pub outcome_json: &'a str,
}

/// A handle to the navigational store. Single-writer by design (a CLI process at a time).
pub struct Db {
    conn: Connection,
    /// The on-disk file, `None` in memory. The indexer keys its per-session locks off it
    /// ([`crate::lock`]); an in-memory store has no other process to exclude.
    path: Option<std::path::PathBuf>,
}

impl Db {
    /// Open (creating if absent) the store at `path`, applying PRAGMAs and migrating.
    pub fn open_at(path: &Path) -> Result<Self> {
        debug!("Db::open_at: path={}", path.display());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn =
            Connection::open(path).with_context(|| format!("failed to open sessions.db at {}", path.display()))?;
        Self::init(conn, Some(path))
    }

    /// The on-disk file this store was opened at; `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// In-memory store for tests.
    pub fn open_memory() -> Result<Self> {
        debug!("Db::open_memory");
        let conn = Connection::open_in_memory().context("failed to open in-memory sessions.db")?;
        Self::init(conn, None)
    }

    /// `path` is `None` for an in-memory store (nothing on disk to snapshot). For an on-disk store,
    /// every `snapshot_before_vN` runs BEFORE the migration ladder, per the house
    /// migration-verification rule (`rules/rust.md`: "Snapshot the DB before the first run of a
    /// schema change"). Each is independently gated on the PRE-migration `user_version`, so a DB
    /// jumping several versions in one open gets one snapshot per step it actually crosses.
    fn init(conn: Connection, path: Option<&Path>) -> Result<Self> {
        apply_pragmas(&conn).context("failed to apply PRAGMAs")?;
        if let Some(path) = path {
            migrate::snapshot_before_v10(&conn, path).context("failed to snapshot the DB before the v10 migration")?;
            migrate::snapshot_before_v11(&conn, path).context("failed to snapshot the DB before the v11 migration")?;
            migrate::snapshot_before_v12(&conn, path).context("failed to snapshot the DB before the v12 migration")?;
            migrate::snapshot_before_v13(&conn, path).context("failed to snapshot the DB before the v13 migration")?;
            migrate::snapshot_before_v14(&conn, path).context("failed to snapshot the DB before the v14 migration")?;
            migrate::snapshot_before_v15(&conn, path).context("failed to snapshot the DB before the v15 migration")?;
            migrate::snapshot_before_v16(&conn, path).context("failed to snapshot the DB before the v16 migration")?;
        }
        migrate::migrate(&conn).context("failed to migrate schema")?;
        // Canonical, the same path `crate::lock` keys on, so the indexer and the move agree on the
        // lock dir whatever alias each was handed.
        let path = path.map(crate::lock::canonical_db_path).transpose()?;
        Ok(Self { conn, path })
    }

    /// Total session rows (archived included).
    pub fn count(&self) -> Result<usize> {
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        Ok(n as usize)
    }

    /// Insert or refresh the row for `parsed`. Parse-derived columns are overwritten; user/Phase-2
    /// columns (`tags`, `summary`, `cost`) are preserved across reindex.
    ///
    /// Skips when the parent transcript mtime is unchanged from the stored value AND the row's
    /// `parse_version` is current. When the mtime matches but `parse_version` is stale, returns
    /// [`Upsert::Backfilled`] and writes NOTHING: the caller collects those and fills the
    /// parse-derived columns through [`Self::set_parse_derived_many`].
    ///
    /// The gate is `parse_version`, NOT `activity_at IS NOT NULL`. A transcript with no parseable
    /// `timestamp` on any record yields `activity_at = None` legitimately, and an `IS NULL` gate would
    /// re-write that row on every reindex forever -- through the content UPDATE arm, which NULLs
    /// `efficiency_json`, so its efficiency would be recomputed on every single run.
    pub fn upsert_session(&self, parsed: &ParsedSession, host: &str) -> Result<Upsert> {
        trace!("Db::upsert_session: session_id={}", parsed.session_id);
        let skip_key = self.skip_key_of(&parsed.session_id)?;
        // Row EXISTENCE, not a parsed timestamp: a row whose stored `modified` is unparseable still
        // exists, so it must take the UPDATE arm or the INSERT below trips the UNIQUE constraint.
        let row_exists = skip_key.is_some();
        if let Some(key) = skip_key
            && key.modified == Some(parsed.modified)
        {
            return Ok(if key.is_unchanged(parsed.modified) {
                Upsert::SkippedUnchanged
            } else {
                Upsert::Backfilled
            });
        }

        let transcript = parsed
            .jsonl_paths
            .first()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let title = parsed.title();
        let created = parsed.created.map(|d| d.to_rfc3339());
        let modified = parsed.modified.to_rfc3339();
        let cwd = parsed.cwd.as_ref().map(|p| p.to_string_lossy().into_owned());
        let project_dir = parsed.project_dir.to_string_lossy().into_owned();

        let activity_at = parsed.activity_at.map(|d| d.to_rfc3339());

        let outcome = if row_exists {
            // A changed transcript invalidates the derived efficiency annotation: NULL it (and its
            // indexed scalars) so the next `reindex_efficiency` pass (the `efficiency IS NULL`
            // predicate) recomputes it against the grown transcript rather than serving a stale
            // number (derived fields must never diverge from their source). This rides the content
            // UPDATE's own `updated_at` bump -- a legitimate content change -- so it is unaffected by
            // the derived-annotation no-bump rule that governs [`Self::set_efficiency_many`].
            self.conn.execute(
                "UPDATE sessions SET cwd=?2, project_dir=?3, transcript_path=?4, title=?5, \
                 first_prompt=?6, git_branch=?7, model=?8, n_msgs=?9, created=?10, modified=?11, \
                 host=?12, archived=0, activity_at=?13, parse_version=?14, \
                 efficiency_json=NULL, cache_read_share=NULL, tool_errors=NULL, cost_usd=NULL \
                 WHERE session_id=?1",
                params![
                    parsed.session_id,
                    cwd,
                    project_dir,
                    transcript,
                    title,
                    parsed.first_prompt,
                    parsed.git_branch,
                    parsed.model,
                    parsed.n_msgs as i64,
                    created,
                    modified,
                    host,
                    activity_at,
                    session::PARSE_VERSION,
                ],
            )?;
            Upsert::Updated
        } else {
            self.conn.execute(
                "INSERT INTO sessions (session_id, cwd, project_dir, transcript_path, title, \
                 first_prompt, git_branch, model, n_msgs, created, modified, host, activity_at, \
                 parse_version) \
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    parsed.session_id,
                    cwd,
                    project_dir,
                    transcript,
                    title,
                    parsed.first_prompt,
                    parsed.git_branch,
                    parsed.model,
                    parsed.n_msgs as i64,
                    created,
                    modified,
                    host,
                    activity_at,
                    session::PARSE_VERSION,
                ],
            )?;
            Upsert::Inserted
        };

        let id: i64 = self.conn.query_row(
            "SELECT id FROM sessions WHERE session_id = ?1",
            params![parsed.session_id],
            |r| r.get(0),
        )?;
        let (tags, summary): (String, Option<String>) =
            self.conn
                .query_row("SELECT tags, summary FROM sessions WHERE id = ?1", params![id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
        self.rebuild_high_signal_fts(id, title.as_deref(), &tags, summary.as_deref())?;
        self.rebuild_body_fts(id, &parsed.body)?;
        Ok(outcome)
    }

    /// Rows the efficiency backfill should compute, archived or not, each with the path fields the
    /// pricing resolver needs: un-annotated rows (`efficiency_json IS NULL`), plus annotated rows whose
    /// blob predates per-day buckets (no `$.aggregate.raw."by-day"` key, schema v15) or per-call counts
    /// (no `$.aggregate.raw."skill-calls"` key, schema v16).
    ///
    /// This is the backfill/reindex predicate: `upsert_session` skips rows whose transcript mtime is
    /// unchanged, so a bare v6 migration leaves every EXISTING session's efficiency `NULL` forever --
    /// this query is how the `efficiency` crate finds those un-annotated sessions independent of the
    /// mtime skip-key.
    ///
    /// Whether a row has buckets is read from the BLOB, not from a version column. A column would
    /// drift: an older clyde keeps running on a v15 catalog ([`migrate::migrate`] returns early once
    /// `user_version >= SCHEMA_VERSION`) and can rewrite a blob without `by-day` while the column
    /// still claimed one. Reading the key means the next new-binary reindex simply picks such a row
    /// up again. [`EfficiencyCandidate::stored_tokens`] tells the caller which kind each row is, and
    /// [`EfficiencyCandidate::stored_has_skill_calls`] which dedupe rule its blob was priced under, because
    /// the two fail differently: a bucket-less row whose bytes are gone keeps its stored accounting
    /// rather than being counted unrecoverable. `json_valid` guards the extract so one corrupt blob
    /// cannot fail the whole query; such a row is left for `report collect` to reject by name.
    ///
    /// The `archived = 0` clause is deliberately GONE. `archived` is set by [`Self::reconcile_archived`]
    /// when `transcript_path` no longer exists on disk, so it records transcript AVAILABILITY, never
    /// whether the session happened or what it cost. Filtering on it here meant an archived row could
    /// never be priced even though clyde holds a durable staged copy of its transcript, which is what
    /// staging is for. Callers resolve each candidate's bytes through `common::scan::pricing_files`
    /// (live and staged layouts unioned) and treat an empty result as unrecoverable.
    pub fn sessions_missing_efficiency(&self) -> Result<Vec<EfficiencyCandidate>> {
        debug!("Db::sessions_missing_efficiency");
        let mut stmt = self.conn.prepare(
            "SELECT session_id, transcript_path, project_dir, staged_path, \
             CASE WHEN efficiency_json IS NULL THEN NULL ELSE \
               coalesce(json_extract(efficiency_json, '$.aggregate.raw.\"input-tokens\"'), 0) \
             + coalesce(json_extract(efficiency_json, '$.aggregate.raw.\"output-tokens\"'), 0) \
             + coalesce(json_extract(efficiency_json, '$.aggregate.raw.\"cache-read-tokens\"'), 0) \
             + coalesce(json_extract(efficiency_json, '$.aggregate.raw.\"cache-5m-write-tokens\"'), 0) \
             + coalesce(json_extract(efficiency_json, '$.aggregate.raw.\"cache-1h-write-tokens\"'), 0) END, \
             json_extract(efficiency_json, '$.aggregate.raw.\"skill-calls\"') IS NOT NULL \
             FROM sessions WHERE efficiency_json IS NULL \
             OR (json_valid(efficiency_json) AND \
               (json_extract(efficiency_json, '$.aggregate.raw.\"by-day\"') IS NULL \
                OR json_extract(efficiency_json, '$.aggregate.raw.\"skill-calls\"') IS NULL))",
        )?;
        let candidates: Vec<EfficiencyCandidate> = stmt
            .query_map([], |r| {
                Ok(EfficiencyCandidate {
                    session_id: r.get(0)?,
                    transcript_path: r.get::<_, String>(1)?.into(),
                    project_dir: r.get(2)?,
                    staged_path: r.get::<_, Option<String>>(3)?.map(PathBuf::from),
                    stored_tokens: r.get::<_, Option<i64>>(4)?.map(|t| t.max(0) as u64),
                    stored_has_skill_calls: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        debug!(
            "Db::sessions_missing_efficiency: count={} bucket-less-blobs={}",
            candidates.len(),
            candidates.iter().filter(|c| c.has_blob()).count()
        );
        Ok(candidates)
    }

    /// Persist the computed efficiency for each session in `writes`, WITHOUT advancing `updated_at`.
    ///
    /// Efficiency is a derived READ-side annotation, not a content change (design "Persistence
    /// shape"): bumping the export cursor for it would make every `session export --cursor` consumer
    /// re-fetch the whole catalog after a backfill. The v5 revision trigger fires on ANY `UPDATE` that
    /// leaves `updated_at` untouched, so a plain efficiency `UPDATE` would advance it. This method
    /// suppresses that by DROPPING the `sessions_updated_at_update` trigger, doing the writes, and
    /// recreating it -- all in ONE transaction, exactly mirroring the v5 "backfill before the triggers
    /// exist" precedent. On any error the transaction rolls back and the trigger is restored, so the
    /// suppression can never leak past this call. The five columns (`efficiency_json` + the three
    /// indexed scalars + `outcome_json`) are written together from the caller's single computed
    /// struct, so the indexed scalars can never diverge from the JSON and outcomes land in the same
    /// trigger-suppressed batch. Returns the number of rows actually updated (a
    /// `session_id` absent from the catalog updates 0 rows). Empty `writes` is a no-op.
    pub fn set_efficiency_many(&self, writes: &[EfficiencyWrite<'_>]) -> Result<usize> {
        debug!("Db::set_efficiency_many: writes={}", writes.len());
        if writes.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        // Suppress the revision trigger for the batch (see the method doc).
        let written = without_revision_trigger(&tx, "set_efficiency", || {
            let mut written = 0usize;
            for w in writes {
                let n = tx.execute(
                    "UPDATE sessions SET efficiency_json=?2, cache_read_share=?3, tool_errors=?4, cost_usd=?5, \
                     outcome_json=?6 WHERE session_id=?1",
                    params![
                        w.session_id,
                        w.efficiency_json,
                        w.cache_read_share,
                        w.tool_errors,
                        w.cost_usd,
                        w.outcome_json
                    ],
                )?;
                written += n;
                trace!("Db::set_efficiency_many: session_id={} rows={}", w.session_id, n);
            }
            Ok(written)
        })?;
        tx.commit()?;
        debug!("Db::set_efficiency_many: wrote efficiency for {written} rows (updated_at unchanged)");
        Ok(written)
    }

    fn rebuild_high_signal_fts(&self, id: i64, title: Option<&str>, tags: &str, summary: Option<&str>) -> Result<()> {
        rebuild_high_signal_fts_on(&self.conn, id, title, tags, summary)
    }

    fn rebuild_body_fts(&self, id: i64, body: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM sessions_body_fts WHERE rowid = ?1", params![id])?;
        self.conn.execute(
            "INSERT INTO sessions_body_fts (rowid, body) VALUES (?1,?2)",
            params![id, body],
        )?;
        Ok(())
    }

    /// Set the tags for a session (space-joined storage), rebuilding the high-signal FTS row.
    ///
    /// When `tags` is non-empty, marks `tags_source = 'manual'` so enrichment preserves them by
    /// default (including when the session was already enriched). When `tags` is empty (clearing),
    /// resets `tags_source` to `NULL` so a later `enrich` pass can re-tag the session.
    ///
    /// Returns `false` if no such session exists.
    pub fn set_tags(&self, session_id: &str, tags: &[String]) -> Result<bool> {
        debug!("Db::set_tags: session_id={} tags={:?}", session_id, tags);
        let joined = tags.join(" ");
        // Non-empty -> 'manual'; empty (clear) -> NULL so enrich can re-tag.
        let tags_source: Option<&str> = if tags.is_empty() { None } else { Some("manual") };
        let row: Option<(i64, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT id, title, summary FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((id, title, summary)) = row else {
            return Ok(false);
        };
        self.conn.execute(
            "UPDATE sessions SET tags = ?2, tags_source = ?3 WHERE id = ?1",
            params![id, joined, tags_source],
        )?;
        self.rebuild_high_signal_fts(id, title.as_deref(), &joined, summary.as_deref())?;
        Ok(true)
    }

    /// Record the directory holding the durable staged copy for a session. Returns `false` if no
    /// such session exists.
    pub fn set_staged_path(&self, session_id: &str, staged_dir: &Path) -> Result<bool> {
        debug!(
            "Db::set_staged_path: session_id={} dir={}",
            session_id,
            staged_dir.display()
        );
        let n = self.conn.execute(
            "UPDATE sessions SET staged_path = ?2 WHERE session_id = ?1",
            params![session_id, staged_dir.to_string_lossy()],
        )?;
        Ok(n > 0)
    }

    /// Every distinct session cwd still on disk, archived rows included. Claude Code reads
    /// `cleanupPeriodDays` from a project's `.claude/settings{,.local}.json`, and a project whose
    /// sessions were all reaped can still hold the file that sets the window.
    pub fn project_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT cwd FROM sessions WHERE cwd IS NOT NULL")?;
        let cwds: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let on_disk: Vec<PathBuf> = cwds.into_iter().map(PathBuf::from).filter(|p| p.is_dir()).collect();
        debug!("Db::project_dirs: {} distinct cwds still on disk", on_disk.len());
        Ok(on_disk)
    }

    /// Non-archived sessions eligible for staging: all of them when `dormant_before` is `None`, else
    /// only those whose [`SessionRecord::dormancy_at`] is at or before the cutoff.
    ///
    /// This filter is the one that matters most for money: it feeds `stage_dormant`, the sweep that
    /// copies a dormant transcript to durable storage before Claude Code's 30-day TTL reaps it. A
    /// wholesale mtime reset made every session look fresh here, so the sweep found no work and the
    /// sessions it would have saved became permanently unpriceable.
    pub fn staging_candidates(&self, dormant_before: Option<Timestamp>) -> Result<Vec<SessionRecord>> {
        debug!("Db::staging_candidates: dormant_before={:?}", dormant_before);
        let filters = Filters {
            since: None,
            include_archived: false,
            ..Default::default()
        };
        let all = self.list(&filters)?;
        let candidates = match dormant_before {
            Some(cutoff) => all.into_iter().filter(|r| r.dormancy_at() <= cutoff).collect(),
            None => all,
        };
        Ok(candidates)
    }

    /// Mark rows whose transcript no longer exists on disk as archived (TTL-reaped), and clear
    /// the flag on any that reappeared. Returns the count currently archived.
    pub fn reconcile_archived(&self) -> Result<usize> {
        debug!("Db::reconcile_archived");
        let mut stmt = self
            .conn
            .prepare("SELECT id, transcript_path, archived FROM sessions")?;
        let rows: Vec<(i64, String, bool)> = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut archived_count = 0usize;
        let mut flips: Vec<(i64, i64)> = Vec::new();
        for (id, path, was_archived) in rows {
            let exists = Path::new(&path).exists();
            if !exists {
                archived_count += 1;
            }
            if exists == was_archived {
                // exists && archived -> clear; !exists && !archived -> set.
                flips.push((id, (!exists) as i64));
            }
        }
        // ONE transaction, like every other bulk writer in this file (`set_efficiency_many`,
        // `set_parse_derived_many`, `clear_probe`, `restore_repo`). This runs over the entire
        // catalog on every reindex, and unbatched each flip autocommits on its own: a bulk
        // archive/unarchive event or a TTL sweep that reaps many transcripts at once paid N commits
        // where one does.
        if !flips.is_empty() {
            let tx = self.conn.unchecked_transaction()?;
            {
                let mut stmt = tx.prepare("UPDATE sessions SET archived = ?2 WHERE id = ?1")?;
                for (id, archived) in &flips {
                    stmt.execute(params![id, archived])?;
                }
            }
            tx.commit()?;
        }
        debug!(
            "Db::reconcile_archived: archived={archived_count} flipped={}",
            flips.len()
        );
        Ok(archived_count)
    }

    /// Fetch one record by session id.
    pub fn get(&self, session_id: &str) -> Result<Option<SessionRecord>> {
        let sql = format!("SELECT {COLS} FROM sessions s WHERE s.session_id = ?1");
        let rec = self.conn.query_row(&sql, params![session_id], map_record).optional()?;
        Ok(rec)
    }

    /// The persisted `efficiency_json` blob (schema v6) for one session, or `None` when the row
    /// carries no computed efficiency yet (`efficiency_json` NULL) or the session id is absent.
    ///
    /// This is the READ half of the v6 annotation `set_efficiency_many` writes: the `session_efficiency`
    /// MCP tool (and any other read-side consumer in `sessions`, which -- per the design's dependency
    /// direction `efficiency -> sessions` -- cannot name the `efficiency` crate's types) pulls the stored
    /// blob back out as an opaque string, exactly as the export contract does. The caller parses it into
    /// a `serde_json::Value`, failing loudly on a corrupt blob.
    pub fn get_efficiency_json(&self, session_id: &str) -> Result<Option<String>> {
        debug!("Db::get_efficiency_json: session_id={session_id}");
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT efficiency_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        debug!(
            "Db::get_efficiency_json: session_id={session_id} present={}",
            json.is_some()
        );
        Ok(json)
    }

    /// The persisted `outcome_json` blob (schema v8) for one session, or `None` when the row carries
    /// no computed outcomes yet (`outcome_json` NULL = not reindexed) or the session id is absent. A
    /// reindexed session with no observed outcome stores an all-empty `Outcomes` OBJECT, not NULL, so
    /// `Some("{...}")` with empty fields is distinct from `None` "not yet reindexed".
    ///
    /// The read half of the v8 annotation `set_efficiency_many` writes. Like `get_efficiency_json`,
    /// `sessions` returns the blob as an opaque string -- the dependency direction is
    /// `efficiency -> sessions`, so `sessions` cannot name the `Outcomes` type; the caller (report,
    /// Phase 4) parses it. The Phase 3 bulk read returns this alongside `efficiency_json`.
    pub fn get_outcome_json(&self, session_id: &str) -> Result<Option<String>> {
        debug!("Db::get_outcome_json: session_id={session_id}");
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT outcome_json FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        debug!(
            "Db::get_outcome_json: session_id={session_id} present={}",
            json.is_some()
        );
        Ok(json)
    }

    /// Resolve a session id from an exact id or a unique prefix (fuzzy `open`).
    pub fn resolve_id(&self, needle: &str) -> Result<Vec<String>> {
        let like = format!("{needle}%");
        let mut stmt = self.conn.prepare(
            "SELECT session_id FROM sessions WHERE session_id = ?1 OR session_id LIKE ?2 \
             ORDER BY (session_id = ?1) DESC, modified DESC LIMIT 10",
        )?;
        let ids: Vec<String> = stmt
            .query_map(params![needle, like], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(ids)
    }

    /// Metadata-filtered listing, most-recent first.
    pub fn list(&self, filters: &Filters) -> Result<Vec<SessionRecord>> {
        debug!("Db::list: filters={:?}", filters);
        let mut sql = format!("SELECT {COLS} FROM sessions s WHERE 1=1");
        let mut binds: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
        append_filters(&mut sql, &mut binds, filters);
        sql.push_str(" ORDER BY s.modified DESC");
        if let Some(limit) = filters.limit {
            sql.push_str(" LIMIT ?");
            binds.push(Box::new(limit as i64));
        }

        let mut stmt = self.conn.prepare(&sql)?;
        let bind_refs: Vec<&dyn rusqlite::types::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
        let records = stmt
            .query_map(bind_refs.as_slice(), map_record)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(records)
    }

    /// Full-text search. Ranks high-signal (title/tags/summary) matches first, then appends
    /// body-only matches not already surfaced. `limit` caps the combined result. Each hit carries
    /// a `snippet()` excerpt (highlight markers `**...**`, ellipsis `...`) from whichever indexed
    /// column matched.
    ///
    /// AND->OR fallback: the query first runs with FTS5's implicit AND (every token required). If
    /// that pass returns zero hits across BOTH tiers combined, the same tokens are rerun OR-joined
    /// and `fallback` is set on the response so the caller knows the results are the degraded
    /// (any-token) match rather than a strict one. Tiering (high-signal first, deduped body
    /// second) applies identically to the OR pass.
    ///
    /// Body-tier ranking (relevance sort): the high-signal tier keeps pure bm25 (title/tags/summary
    /// matches are short and bm25 behaves), but the body tier is re-ranked in Rust via weighted
    /// Reciprocal Rank Fusion over an overfetched [`RERANK_POOL_MIN`]-bounded candidate pool (see
    /// [`Self::rerank_body`]). Under OR fallback, distinct-term coverage sorts the body tier first
    /// and fusion second, and each body hit carries `terms-matched`/`terms-total`. Recency sort
    /// dissolves both the tiering and the re-rank (the caller asked for date order).
    ///
    /// `unenriched` surfaces the enrichment gap alongside the ranking: `in_results` is a Rust-side
    /// count of returned hits with `summary IS NULL` (degraded-ranking candidates the agent is
    /// actually looking at), `in_catalog` reuses [`Self::enrich_summary`]'s `never_enriched` count
    /// (every un-enriched row, whether or not it surfaced here) so the agent can tell "this result
    /// set is degraded" from "the whole catalog still has a backlog".
    pub fn search(
        &self,
        query: &str,
        limit: Option<usize>,
        include_archived: bool,
        sort: SortBy,
    ) -> Result<SearchResults> {
        debug!("Db::search: query={:?} limit={:?} sort={:?}", query, limit, sort);
        // Clamp at this shared chokepoint so no caller (the CLI forwards --limit unclamped) can grow
        // the re-rank pool -- and thus the coverage `rowid IN (...)` bind list -- past SQLite's
        // host-parameter cap.
        let limit = limit.unwrap_or(DEFAULT_SEARCH_LIMIT).min(SEARCH_LIMIT_MAX);
        // The per-term quoted tokens drive distinct-term coverage under OR fallback; identical
        // tokenization to `fts_query`, computed once here so both passes reuse it.
        let tokens = quoted_tokens(query);

        let and_hits = match fts_query(query, QueryMode::And) {
            Some(fts) => self.search_pass(&fts, include_archived, limit, sort, QueryMode::And, &tokens)?,
            None => Vec::new(),
        };
        if !and_hits.is_empty() {
            debug!("Db::search: AND pass returned {} hits", and_hits.len());
            let unenriched = self.unenriched_counts(&and_hits)?;
            return cap_search_response(SearchResults {
                count: and_hits.len(),
                results: and_hits,
                fallback: None,
                unenriched,
                truncated: false,
            });
        }

        let or_hits = match fts_query(query, QueryMode::Or) {
            Some(fts) => self.search_pass(&fts, include_archived, limit, sort, QueryMode::Or, &tokens)?,
            None => Vec::new(),
        };
        let fallback = if or_hits.is_empty() { None } else { Some(Fallback::Or) };
        debug!(
            "Db::search: AND pass empty, OR fallback returned {} hits (fallback={:?})",
            or_hits.len(),
            fallback
        );
        let unenriched = self.unenriched_counts(&or_hits)?;
        cap_search_response(SearchResults {
            count: or_hits.len(),
            results: or_hits,
            fallback,
            unenriched,
            truncated: false,
        })
    }

    /// The enrichment-gap counts for a `search` response: `in_results` counts `hits` with
    /// `summary IS NULL` (Rust-side, since `summary` is already in [`COLS`]); `in_catalog` reuses
    /// [`Self::enrich_summary`]'s `never_enriched` (`enriched_at IS NULL`) count across the whole
    /// catalog, not just the returned hits.
    fn unenriched_counts(&self, hits: &[SearchHit]) -> Result<Unenriched> {
        let in_results = hits.iter().filter(|h| h.record.summary.is_none()).count();
        let in_catalog = self.enrich_summary()?.never_enriched;
        debug!("Db::unenriched_counts: in_results={in_results} in_catalog={in_catalog}");
        Ok(Unenriched { in_results, in_catalog })
    }

    /// Run one FTS pass (`fts` already token-quoted and joined AND/OR by [`fts_query`]) across
    /// both tiers, dedupe, re-rank the body tier, and truncate to `limit`. Shared by the AND pass
    /// and the OR fallback pass in [`Self::search`]; `mode` selects whether distinct-term coverage
    /// applies (OR only), and `tokens` (the per-term quoted forms) feed that coverage.
    ///
    /// The high-signal tier is bounded by `limit` and keeps pure bm25. The body tier overfetches a
    /// [`RERANK_POOL_MIN`]-bounded candidate pool so the re-rank sees the sessions the raw-bm25 SQL
    /// `LIMIT` would otherwise truncate, then (under relevance) fuses via weighted RRF before the
    /// combined list is trimmed to `limit`.
    fn search_pass(
        &self,
        fts: &str,
        include_archived: bool,
        limit: usize,
        sort: SortBy,
        mode: QueryMode,
        tokens: &[String],
    ) -> Result<Vec<SearchHit>> {
        let high = self.search_table(
            "sessions_fts",
            fts,
            include_archived,
            MatchSource::HighSignal,
            limit,
            sort,
        )?;
        let seen: std::collections::HashSet<String> = high.iter().map(|h| h.record.session_id.clone()).collect();

        // Body tier: overfetch the candidate pool (RERANK_POOL) so the Rust-side re-rank can rescue
        // a session the raw-bm25 `LIMIT` would have truncated, then dedupe against the high-signal
        // hits already surfaced. In recency mode the pool is a strict superset of the most-recent
        // `limit` body rows (each table is `ORDER BY s.modified DESC`), so the global recency
        // re-sort + `truncate` below cannot drop a row that belongs in the final window.
        let pool_size = (RERANK_POOL_FACTOR * limit).max(RERANK_POOL_MIN);
        let mut body: Vec<SearchHit> = self
            .search_table(
                "sessions_body_fts",
                fts,
                include_archived,
                MatchSource::Body,
                pool_size,
                sort,
            )?
            .into_iter()
            .filter(|h| !seen.contains(&h.record.session_id))
            .collect();
        debug!(
            "Db::search_pass: mode={:?} sort={:?} high={} body_pool={}",
            mode,
            sort,
            high.len(),
            body.len()
        );

        match sort {
            SortBy::Relevance => {
                // Distinct-term coverage only under OR fallback: for an AND pass every hit matched
                // every term by construction, so coverage carries no information and stays `None`.
                if mode == QueryMode::Or {
                    self.annotate_body_coverage(&mut body, tokens)?;
                }
                // Body tier re-ranked in Rust (high-signal keeps pure bm25). Weighted RRF, with
                // distinct-term coverage as the primary key under OR fallback.
                rerank_body(&mut body, mode == QueryMode::Or);
                let mut hits = high;
                hits.extend(body);
                hits.truncate(limit);
                Ok(hits)
            }
            // Recency dissolves the tiering AND the relevance re-rank: the caller asked for date
            // order, so merge, re-sort globally by (modified DESC, score ASC, id DESC), and
            // truncate. `f64::total_cmp` gives a NaN-safe total order on the score; `id` (the
            // integer rowid) is the stable tertiary key matching the SQL `s.id DESC` clause.
            SortBy::Recency => {
                let mut hits = high;
                hits.extend(body);
                hits.sort_by(|a, b| {
                    b.record
                        .modified
                        .cmp(&a.record.modified)
                        .then_with(|| a.score.total_cmp(&b.score))
                        .then_with(|| b.record.id.cmp(&a.record.id))
                });
                hits.truncate(limit);
                Ok(hits)
            }
        }
    }

    /// Annotate each body-tier hit with distinct-term coverage: how many of the query `tokens` its
    /// body matched (`terms_matched`), out of the total (`terms_total`). Computed exactly by
    /// re-running each token's `MATCH` restricted to the candidate-pool rowids (`WHERE rowid IN
    /// (...)`), so it is bounded by token count x pool size and never undercounts. No-op when the
    /// pool is empty. Only called under OR fallback (see [`Self::search_pass`]).
    fn annotate_body_coverage(&self, body: &mut [SearchHit], tokens: &[String]) -> Result<()> {
        if body.is_empty() || tokens.is_empty() {
            return Ok(());
        }
        let total = tokens.len();
        let rowids: Vec<i64> = body.iter().map(|h| h.record.id).collect();
        let placeholders = vec!["?"; rowids.len()].join(",");
        // `sessions_body_fts` is a hardcoded identifier; the token and every rowid are bound.
        let sql = format!(
            "SELECT sessions_body_fts.rowid FROM sessions_body_fts \
             WHERE sessions_body_fts MATCH ? AND sessions_body_fts.rowid IN ({placeholders})"
        );
        let mut stmt = self.conn.prepare(&sql)?;

        let mut matched_counts: std::collections::HashMap<i64, usize> = rowids.iter().map(|&r| (r, 0)).collect();
        for token in tokens {
            let mut binds: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::with_capacity(1 + rowids.len());
            binds.push(Box::new(token.clone()));
            for &r in &rowids {
                binds.push(Box::new(r));
            }
            let bind_refs: Vec<&dyn rusqlite::types::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
            let matched: Vec<i64> = stmt
                .query_map(bind_refs.as_slice(), |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in matched {
                if let Some(c) = matched_counts.get_mut(&id) {
                    *c += 1;
                }
            }
        }
        for hit in body.iter_mut() {
            hit.terms_matched = Some(matched_counts.get(&hit.record.id).copied().unwrap_or(0));
            hit.terms_total = Some(total);
        }
        Ok(())
    }

    fn search_table(
        &self,
        fts_table: &str,
        fts_query: &str,
        include_archived: bool,
        matched: MatchSource,
        limit: usize,
        sort: SortBy,
    ) -> Result<Vec<SearchHit>> {
        // `fts_table` is a hardcoded identifier (never user input), so interpolating it is safe;
        // the user query is bound via params. The `ORDER BY` clause is chosen from a fixed `match`
        // of two compile-time string literals -- no user input ever reaches the SQL string.
        let order_by = match sort {
            SortBy::Relevance => "score, s.modified DESC, s.id DESC",
            SortBy::Recency => "s.modified DESC, score, s.id DESC",
        };
        // `snippet()`'s column argument (-1) picks whichever indexed column of `fts_table`
        // contains the match ("best column"), so one call covers both the high-signal table
        // (title/tags/summary) and the body table without per-table branching.
        let sql = format!(
            "SELECT {COLS}, bm25({fts_table}) AS score, \
             snippet({fts_table}, -1, ?4, ?5, ?6, ?7) AS snippet FROM {fts_table} \
             JOIN sessions s ON s.id = {fts_table}.rowid \
             WHERE {fts_table} MATCH ?1 AND (?2 = 1 OR s.archived = 0) \
             ORDER BY {order_by} LIMIT ?3"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let hits = stmt
            .query_map(
                params![
                    fts_query,
                    include_archived as i64,
                    limit as i64,
                    SNIPPET_HIGHLIGHT_START,
                    SNIPPET_HIGHLIGHT_END,
                    SNIPPET_ELLIPSIS,
                    SNIPPET_MAX_TOKENS,
                ],
                |row| {
                    Ok(SearchHit {
                        record: map_record(row)?,
                        matched,
                        // COLS has `COLS_LEN` columns (indices 0..COLS_LEN); bm25 score is appended
                        // immediately after, and the snippet() excerpt after that. Derived from the
                        // const rather than restated, so growing COLS cannot silently shift these.
                        score: row.get(COLS_LEN)?,
                        snippet: row.get(COLS_LEN + 1)?,
                        // Coverage is filled in later, only for the body tier under OR fallback
                        // (see `Db::annotate_body_coverage`); `None` on every raw hit.
                        terms_matched: None,
                        terms_total: None,
                    })
                },
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }
}

/// Rebuild the high-signal FTS row for `id` on an explicit connection (or transaction, via Deref),
/// so both the autocommit callers and the transactional [`Db::set_enrichment`] share one body.
fn rebuild_high_signal_fts_on(
    conn: &Connection,
    id: i64,
    title: Option<&str>,
    tags: &str,
    summary: Option<&str>,
) -> Result<()> {
    conn.execute("DELETE FROM sessions_fts WHERE rowid = ?1", params![id])?;
    conn.execute(
        "INSERT INTO sessions_fts (rowid, title, tags, summary) VALUES (?1,?2,?3,?4)",
        params![id, title.unwrap_or(""), tags, summary.unwrap_or("")],
    )?;
    Ok(())
}

/// Append the `repo`/`since`/`until`/`tag`/`model`/`include_archived`/`session_ids` WHERE predicates shared by
/// [`Db::list`] and the Phase 3 bulk catalog read (`db::catalog::Db::catalog`), so the
/// window/metadata filtering logic exists in exactly one place -- the two callers differ only in
/// which columns they select over the same filtered row set. `sql` must already end in an open
/// predicate (`... WHERE 1=1`) before this appends its `AND` clauses; ordering/`LIMIT` are the
/// caller's own concern (added after this returns).
fn append_filters(sql: &mut String, binds: &mut Vec<Box<dyn rusqlite::types::ToSql>>, filters: &Filters) {
    if !filters.include_archived {
        sql.push_str(" AND s.archived = 0");
    }
    if let Some(repo) = &filters.repo {
        append_repo_filter(sql, binds, repo);
    }
    if let Some(since) = &filters.since {
        sql.push_str(" AND s.modified >= ?");
        binds.push(Box::new(since.to_rfc3339()));
    }
    if let Some(until) = &filters.until {
        // Inclusive upper bound, mirroring `since`'s inclusive lower bound, so a window is the
        // closed interval `[since, until]` (design doc M2: session-level windowing selects whole
        // sessions whose row falls in `[since,until]`). A boundary session modified EXACTLY at
        // `until` is included; one modified any instant after it is excluded.
        sql.push_str(" AND s.modified <= ?");
        binds.push(Box::new(until.to_rfc3339()));
    }
    if let Some(tag) = &filters.tag {
        sql.push_str(" AND (s.tags = ? OR s.tags LIKE ? OR s.tags LIKE ? OR s.tags LIKE ?)");
        binds.push(Box::new(tag.clone()));
        binds.push(Box::new(format!("{tag} %")));
        binds.push(Box::new(format!("% {tag}")));
        binds.push(Box::new(format!("% {tag} %")));
    }
    if let Some(model) = &filters.model {
        sql.push_str(" AND s.model LIKE ?");
        binds.push(Box::new(format!("%{model}%")));
    }
    if let Some(ids) = &filters.session_ids {
        append_session_ids_filter(sql, binds, ids);
    }
}

/// Restrict to the given session ids. An empty set matches nothing rather than dropping the
/// predicate, so "none of these" never widens into "all of them".
fn append_session_ids_filter(sql: &mut String, binds: &mut Vec<Box<dyn rusqlite::types::ToSql>>, ids: &[String]) {
    debug!("db::append_session_ids_filter: ids={}", ids.len());
    if ids.is_empty() {
        sql.push_str(" AND 0");
        return;
    }
    let placeholders = vec!["?"; ids.len()].join(", ");
    sql.push_str(&format!(" AND s.session_id IN ({placeholders})"));
    for id in ids {
        binds.push(Box::new(id.clone()));
    }
}

/// Append the `--repo` predicate shared by EVERY read path (`ls`, the Phase 3 catalog the report
/// consumes, and `session export`), so the flag can never mean one thing on one surface and
/// something else on another.
///
/// Predicates on the persisted `s.repo` attribution (schema v10), NOT on `s.cwd`/`s.project_dir`.
/// Those paths are the input to ONE of the four resolution rules; `s.repo` is the answer all four
/// produce. Filtering on the path re-derives an attribution the chain already made and disagrees
/// with it: a session resolved by `files-touched` or `git-origin` exports `repo: "org/name"` and was
/// nonetheless EXCLUDED by `--repo org/name` whenever its cwd was `$HOME` or a temp dir -- the
/// "one name, two answers" defect the repo column exists to kill.
///
/// Substring, not exact: `--repo clyde` matching `tatari-tv/clyde` is the ergonomic the path form
/// had, and it survives the move because `s.repo` still carries the org prefix. `%`/`_` in the value
/// are LIKE wildcards, so they are escaped (with `\`) and matched as literals. A session with NO
/// persisted repo matches NO repo filter -- fail closed: no attribution beats a wrong one.
fn append_repo_filter(sql: &mut String, binds: &mut Vec<Box<dyn rusqlite::types::ToSql>>, repo: &str) {
    debug!("db::append_repo_filter: repo={repo:?}");
    sql.push_str(r" AND s.repo LIKE ? ESCAPE '\'");
    binds.push(Box::new(format!("%{}%", escape_like(repo))));
}

/// Escape SQLite `LIKE` metacharacters (`%`, `_`, and the `\` escape char itself) so a filter value
/// is matched as a literal, not a pattern. Paired with an `ESCAPE '\'` clause on the `LIKE`.
fn escape_like(s: &str) -> String {
    s.replace('\\', r"\\").replace('%', r"\%").replace('_', r"\_")
}

/// Run `f` with the `sessions_updated_at_update` revision trigger dropped, then recreate it.
///
/// THE definition of "write derived annotations without advancing `updated_at`". Six sites spelled
/// this sandwich out by hand -- `set_efficiency_many`, `set_parse_derived_many`, and the v7/v8/v9/v10
/// migration resets -- and it is exactly the kind of sequence that must not be hand-copied: drop
/// without restore and the revision cursor stops advancing for every later write on the connection.
/// `label` prefixes both error contexts so a failure still names which write was running.
///
/// The INSERT trigger is never dropped; only the UPDATE trigger can fire on these writes.
///
/// NOT restored on the error path, deliberately and unchanged from the six copies: every caller runs
/// this inside a transaction (its own, or the caller's migration transaction), so a propagated error
/// rolls the DROP back with everything else. A restore here would run against a transaction that is
/// about to be discarded.
pub(crate) fn without_revision_trigger<T>(conn: &Connection, label: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    conn.execute_batch("DROP TRIGGER IF EXISTS sessions_updated_at_update;")
        .with_context(|| format!("{label}: suppress the revision UPDATE trigger"))?;
    let out = f()?;
    conn.execute_batch(V5_TRIGGERS_SQL)
        .with_context(|| format!("{label}: restore the revision UPDATE trigger"))?;
    Ok(out)
}

/// Apply the four mandatory PRAGMAs. WAL is per-database (sticky); the rest are per-connection.
fn apply_pragmas(conn: &Connection) -> Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "busy_timeout", BUSY_TIMEOUT_MS)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

fn map_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    // Column indices correspond to COLS order (0-based):
    //  0  s.id
    //  1  s.session_id
    //  2  s.cwd
    //  3  s.project_dir
    //  4  s.transcript_path
    //  5  s.title
    //  6  s.first_prompt
    //  7  s.summary
    //  8  s.tags
    //  9  s.git_branch
    // 10  s.model
    // 11  s.n_msgs
    // 12  s.created
    // 13  s.modified
    // 14  s.cost
    // 15  s.host
    // 16  s.archived
    // 17  s.staged_path
    // 18  s.tags_source
    // 19  s.repo         <-- v10, appended so prior indices stay stable
    // 20  s.repo_source
    // 21  s.activity_at  <-- v11, likewise appended (see COLS: appending is a four-site edit)
    let tags: String = row.get(8)?;
    let created: Option<String> = row.get(12)?;
    let modified: String = row.get(13)?;
    let activity_at: Option<String> = row.get(21)?;
    let transcript: String = row.get(4)?;
    Ok(SessionRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        cwd: row.get(2)?,
        project_dir: row.get(3)?,
        transcript_path: transcript.into(),
        title: row.get(5)?,
        first_prompt: row.get(6)?,
        summary: row.get(7)?,
        tags: tags.split_whitespace().map(str::to_string).collect(),
        tags_source: row.get::<_, Option<String>>(18)?,
        git_branch: row.get(9)?,
        repo: row.get(19)?,
        repo_source: row.get(20)?,
        model: row.get(10)?,
        n_msgs: row.get(11)?,
        created: created.as_deref().and_then(parse_dt),
        // The write path stores `modified` as `to_rfc3339()` of a `Timestamp` (canonical UTC,
        // `+00:00`, fixed-width). This means lexicographic `TEXT DESC` is chronologically `DESC` -
        // the SQL `ORDER BY s.modified DESC` is sound without a cast. Fail-closed: an unparseable
        // timestamp falls back to the earliest possible instant so the corrupt row sinks under
        // `modified DESC` ordering rather than floating to the top.
        modified: parse_dt(&modified).unwrap_or(Timestamp::MIN),
        // Stays `None` on an unparseable value rather than falling back to MIN_UTC: `dormancy_at()`
        // then uses `modified`, i.e. exactly today's behavior, instead of declaring the session
        // dormant since the dawn of time and sweeping it on the strength of a corrupt column.
        activity_at: activity_at.as_deref().and_then(parse_dt),
        cost: row.get(14)?,
        host: row.get(15)?,
        archived: row.get::<_, i64>(16)? != 0,
        staged_path: row.get::<_, Option<String>>(17)?.map(PathBuf::from),
    })
}

fn parse_dt(s: &str) -> Option<Timestamp> {
    match parse_rfc3339(s) {
        Ok(d) => Some(d),
        Err(e) => {
            warn!("db: unparseable timestamp {s:?}: {e}");
            None
        }
    }
}

/// How [`fts_query`] joins quoted tokens: FTS5's implicit AND (space-joined, every token
/// required) or an explicit `OR` (any token matches). Both are equally injection-safe because
/// every token is double-quoted before joining -- the joiner itself is always one of these two
/// compile-time literals, never user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryMode {
    And,
    Or,
}

/// Enforce [`SEARCH_RESPONSE_MAX_CHARS`] on a fully-built `SearchResults`: while the serialized JSON
/// would exceed the cap, drop the LAST hit (whole hits only, never a partial), keep `count` in step
/// with the surviving hits, and set `truncated`. Dropping from the end preserves the ranked order,
/// so the hits that survive are the top-ranked ones. Measures on `char` count (not bytes) to stay on
/// UTF-8 boundaries. A small result set is well under the cap and returns with `truncated == false`.
/// Keeps `unenriched.in_results` aligned with the surviving hits by decrementing it whenever a
/// dropped hit had no summary (`in_catalog` is catalog-wide and unaffected).
fn cap_search_response(mut results: SearchResults) -> Result<SearchResults> {
    debug!(
        "cap_search_response: count={} cap={} fallback={:?}",
        results.count, SEARCH_RESPONSE_MAX_CHARS, results.fallback
    );
    loop {
        let chars = serde_json::to_string(&results)
            .context("serializing search response to enforce the response char cap")?
            .chars()
            .count();
        if chars <= SEARCH_RESPONSE_MAX_CHARS || results.results.is_empty() {
            debug!(
                "cap_search_response: final chars={} count={} truncated={}",
                chars, results.count, results.truncated
            );
            return Ok(results);
        }
        if let Some(dropped) = results.results.pop() {
            // `unenriched.in_results` was computed over the full hit set before capping; a dropped
            // hit that had no summary must no longer be counted, or the field over-reports the
            // gap among the RETURNED results.
            if dropped.record.summary.is_none() {
                results.unenriched.in_results = results.unenriched.in_results.saturating_sub(1);
            }
        }
        results.count = results.results.len();
        results.truncated = true;
    }
}

/// Split `user` into whitespace tokens and double-quote each one (embedded `"` doubled) so user
/// input can never inject an FTS5 operator. The single source of tokenization shared by
/// [`fts_query`] (which joins these) and distinct-term coverage (which `MATCH`es each one alone).
///
/// Tokens are de-duplicated by exact string, preserving first-occurrence order, so both consumers
/// see DISTINCT terms: `foo foo bar` yields two tokens, not three. Deduping is harmless for the FTS
/// `MATCH` (matching a term twice is the same as once) and correct for coverage, whose `terms_total`
/// is meant to be the distinct-term count -- without it a repeated term double-counts the
/// denominator (`foo foo bar` -> `terms_total=3`).
fn quoted_tokens(user: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    user.split_whitespace()
        .filter(|t| seen.insert(*t))
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect()
}

/// Build a safe FTS5 query: each whitespace token is double-quoted (so user input can't inject
/// FTS operators), joined per `mode` (AND: FTS5's implicit default; OR: explicit `OR` keyword --
/// safe because the tokens themselves are quoted, so `OR` can only ever be interpreted as the
/// join operator, never smuggled in from user input). Returns `None` when there are no tokens.
fn fts_query(user: &str, mode: QueryMode) -> Option<String> {
    let quoted = quoted_tokens(user);
    if quoted.is_empty() {
        return None;
    }
    let sep = match mode {
        QueryMode::And => " ",
        QueryMode::Or => " OR ",
    };
    Some(quoted.join(sep))
}

/// Re-rank the body-tier candidate pool in place via weighted Reciprocal Rank Fusion. Each hit is
/// scored `RRF_W_REL/(K + rank_bm25) + RRF_W_MSGS/(K + rank_n_msgs) + RRF_W_REC/(K + rank_recency)`
/// where the ranks are 1-based positions on each axis: bm25 ascending (lower score is a better
/// match), `n_msgs` descending, and `modified` descending (most-recent = rank 1). The fusion is
/// scale-free -- every axis contributes a RANK, never a magnitude -- so a high message count cannot
/// swamp relevance. Ties on every axis and on the fused score fall back to `id ASC` for a
/// deterministic order.
///
/// When `coverage_first`, distinct-term coverage (`terms_matched`, set by
/// [`Db::annotate_body_coverage`] under OR fallback) is the primary sort key and the fused score is
/// the secondary key; otherwise (AND pass) fusion alone orders the tier.
fn rerank_body(body: &mut Vec<SearchHit>, coverage_first: bool) {
    let n = body.len();
    if n <= 1 {
        return;
    }

    // 1-based rank on each axis, indexed by the hit's current position. `id ASC` is the stable
    // tiebreak on every axis so the ranks (and the final order) are deterministic.
    let ranks_for = |cmp: &dyn Fn(usize, usize) -> std::cmp::Ordering| -> Vec<usize> {
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by(|&a, &b| cmp(a, b).then_with(|| body[a].record.id.cmp(&body[b].record.id)));
        let mut ranks = vec![0usize; n];
        for (rank, &idx) in order.iter().enumerate() {
            ranks[idx] = rank + 1;
        }
        ranks
    };
    let rank_bm25 = ranks_for(&|a, b| body[a].score.total_cmp(&body[b].score));
    let rank_msgs = ranks_for(&|a, b| body[b].record.n_msgs.cmp(&body[a].record.n_msgs));
    let rank_rec = ranks_for(&|a, b| body[b].record.modified.cmp(&body[a].record.modified));

    let fusion: Vec<f64> = (0..n)
        .map(|i| {
            RRF_W_REL / (RRF_K + rank_bm25[i] as f64)
                + RRF_W_MSGS / (RRF_K + rank_msgs[i] as f64)
                + RRF_W_REC / (RRF_K + rank_rec[i] as f64)
        })
        .collect();

    let mut final_order: Vec<usize> = (0..n).collect();
    final_order.sort_by(|&a, &b| {
        let coverage = if coverage_first {
            let ca = body[a].terms_matched.unwrap_or(0);
            let cb = body[b].terms_matched.unwrap_or(0);
            cb.cmp(&ca)
        } else {
            std::cmp::Ordering::Equal
        };
        coverage
            .then_with(|| fusion[b].total_cmp(&fusion[a]))
            .then_with(|| body[a].record.id.cmp(&body[b].record.id))
    });

    // Apply the permutation without cloning the records: each index is taken exactly once.
    let mut slots: Vec<Option<SearchHit>> = body.drain(..).map(Some).collect();
    let reordered: Vec<SearchHit> = final_order
        .into_iter()
        .map(|i| slots[i].take().expect("rerank permutation index taken exactly once"))
        .collect();
    *body = reordered;
}

/// The `session export` query: contract-record mapping and the `Db::export` / `Db::export_one`
/// methods. Split out of `db.rs` to keep both files under the line-count limit; the export contract
/// is a self-contained surface, so it lives in its own submodule.
mod query;

/// The Phase 3 bulk catalog read (`Db::catalog`): a window-scoped SELECT joining session rows with
/// their RAW `efficiency_json`/`outcome_json` blobs and indexed scalars. Split out for file-size
/// discipline, mirroring `query`'s own-columns-and-mapper shape.
mod catalog;

/// Schema creation + `PRAGMA user_version` migrations (the v1..v10 ladder + `ensure_column`). Split
/// out of `db.rs` for file-size discipline; the schema/trigger consts and `SCHEMA_VERSION` stay here
/// (referenced by the write path too) and are imported by the submodule.
mod migrate;

/// The Phase 2 enrichment write side: `Db::set_enrichment`, `Db::record_enrich_skip`,
/// `Db::record_enrich_failure`, `Db::enrich_candidates`, `Db::tags_are_manual`, and
/// `Db::enrich_summary`, plus schema v12's `scope_version`. Split out for file-size discipline,
/// mirroring `catalog`/`query`/`repo`/`activity`.
mod enrich;
pub(crate) use enrich::{EvidenceRow, evidence_from_row};
pub use enrich::{RoutingRow, ScopeEvidence};

/// Schema v13's routing state: the conclusive-probe record (`Db::record_probe`, `Db::probe_of`,
/// `Db::clear_probe`) and the operator scope override with its audit trail. Its own file rather than
/// an addition to `repo`, because these columns answer "may this leave the machine", not "what repo
/// was this in", and the design's central argument is that conflating the two is the defect.
mod routing;
pub use routing::{BASIS_COUNT, OVERRIDE_PERSONAL, OVERRIDE_WORK, RoutingSummary, ScopeOverride};

/// Schema v11 parse-derived columns: the `(modified, parse_version)` skip key (`Db::skip_key_of`) and
/// the narrow trigger-suppressed backfill write (`Db::set_parse_derived_many`). Split out for file-size
/// discipline, mirroring `catalog`/`query`/`repo`.
mod activity;
pub use activity::{IndexedRow, ParseDerivedWrite, SkipKey};

/// Schema v10 repo attribution: `Db::upsert_repo`, `Db::record_repo_path`, `Db::clear_repo`, and the
/// catalog-backed `common::repo::PathMap` impl. Split out for file-size discipline, mirroring
/// `catalog`/`query`'s own-concern-per-file shape.
mod repo;

/// The `clyde session move` catalog commit (`Db::relocate`): one transaction that rewrites a row's
/// location and REPLACES its repo facts. Split out for file-size discipline.
mod relocate;
pub use relocate::{GateEvidence, RelocateRow};

/// The EMPTY policy's fingerprint (schema v14): what a test with no policy of its own records a
/// decision under and selects candidates with, so the two agree and `scope_policy` stays inert.
#[cfg(test)]
pub(crate) fn no_policy() -> String {
    session::ScopePolicy::default().fingerprint()
}

#[cfg(test)]
mod tests;
