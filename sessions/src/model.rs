//! Typed rows and queries for the navigational store. These are what the `clyde` binary renders.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::Serialize;

/// One row of the `sessions` table: the navigational record for a single session.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct SessionRecord {
    /// Internal rowid; not part of the public/JSON surface.
    #[serde(skip)]
    pub id: i64,
    pub session_id: String,
    pub cwd: Option<String>,
    pub project_dir: String,
    pub transcript_path: PathBuf,
    /// ai-title, else first-prompt (resolved at index time).
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    /// Phase 2 enrichment; `None` until the enrich pass runs.
    pub summary: Option<String>,
    pub tags: Vec<String>,
    /// Provenance of the current tag set: `"manual"` (set by the user via `clyde session tag`),
    /// `"enrich"` (written by the enrichment pass), or `None` (never tagged / cleared).
    pub tags_source: Option<String>,
    pub git_branch: Option<String>,
    /// The persisted `<org>/<repo>` attribution (schema v10), resolved at INDEX time by the
    /// `common::repo` four-rule chain and written upgrade-only. `None` until a rule has fired.
    /// Consumers read this column rather than re-deriving from `cwd`: the filesystem evidence is
    /// gone by the time a report is collected, which is the decay this column exists to stop.
    pub repo: Option<String>,
    /// Which rule resolved [`Self::repo`] (`git-origin` | `known-path` | `files-touched` |
    /// `path-guess`), so a guess is never rendered as an observation. Always written together with
    /// `repo`; `None` exactly when `repo` is `None`.
    pub repo_source: Option<String>,
    pub model: Option<String>,
    pub n_msgs: i64,
    #[serde(with = "common::time::rfc3339::option")]
    pub created: Option<Timestamp>,
    /// MAX message timestamp from the transcript (schema v11): real activity time. `None` on a row
    /// written before the v11 backfill reached it, and legitimately `None` for a transcript with no
    /// parseable `timestamp` on any record. Read through [`Self::dormancy_at`], never directly, so the
    /// `modified` fallback lives in exactly one place.
    ///
    /// `#[serde(skip)]`, like `id`: an internal input to the dormancy decision, not part of the
    /// public/JSON surface. Serializing it would grow every `sessions_search` hit for a field no
    /// consumer asked for, and the response is char-capped (`SEARCH_RESPONSE_MAX_CHARS`), so those
    /// bytes come straight out of the hit budget -- measured, it cost one hit at the cap.
    #[serde(skip)]
    pub activity_at: Option<Timestamp>,
    /// Parent transcript mtime -- the incremental-reindex skip key.
    #[serde(with = "common::time::rfc3339")]
    pub modified: Timestamp,
    /// Phase 4 (cr migration) populates cost; `None` for now.
    pub cost: Option<f64>,
    pub host: String,
    /// `true` once the transcript has been reaped by Claude's 30-day TTL.
    pub archived: bool,
    /// Directory holding the durable staged copy (Phase 1.5), once staged; `None` otherwise.
    /// Survives the TTL reap, so `open`/trace still resolve an archived session's content.
    pub staged_path: Option<PathBuf>,
}

impl SessionRecord {
    /// The instant dormancy is measured from: real activity when known, filesystem mtime otherwise.
    ///
    /// ONE definition, consulted by both `Db::enrich_candidates` and `Db::staging_candidates`, so the
    /// two can never disagree about what "dormant" means. The `modified` fallback is what makes the
    /// v11 backfill window safe: an un-backfilled row behaves exactly as it does today, so no session
    /// that is swept now stops being swept.
    ///
    /// Why this exists: `modified` is filesystem mtime, so a Syncthing sync, a restore, or a `cp -r`
    /// resets it wholesale and every session on the host stops looking dormant. That silently
    /// suppresses the staging sweep standing between a dormant session and permanent unpriceability.
    pub fn dormancy_at(&self) -> Timestamp {
        self.activity_at.unwrap_or(self.modified)
    }
}

/// Where a search hit matched, so ranking can put high-signal hits above body-only hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchSource {
    /// Matched the high-signal projection (title + tags + summary).
    HighSignal,
    /// Matched only in the transcript body (content recall).
    Body,
}

/// Result ordering for `search`. Default is relevance (BM25).
///
/// No clap derive -- the `sessions` crate stays clap-free (shell/core split). The CLI defines its
/// own `ValueEnum` and maps it into this domain enum via `From`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortBy {
    /// BM25 score primary, recency (modified DESC) as tiebreak. High-signal hits remain tiered
    /// above body hits.
    #[default]
    Relevance,
    /// modified DESC primary, BM25 score as tiebreak. Tiering is dissolved: the merged set is
    /// ordered globally by recency.
    Recency,
}

/// A ranked search result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct SearchHit {
    pub record: SessionRecord,
    pub matched: MatchSource,
    /// FTS5 bm25 score (lower is a better match).
    pub score: f64,
    /// FTS5 `snippet()` excerpt from the best-matching column, with the matched term(s) wrapped in
    /// `**...**` highlight markers and long excerpts truncated with a `...` ellipsis. Lets an agent
    /// (or a human reading `clyde session search` output) see *why* a hit matched without opening
    /// the session.
    pub snippet: String,
    /// Distinct query terms this body-tier hit matched, out of [`Self::terms_total`]. Present ONLY
    /// under OR fallback for body-tier hits: coverage is meaningless for an AND pass (every AND hit
    /// matched every term by construction) and the high-signal tier keeps pure bm25, so it is
    /// `None` there. Drives coverage-first ordering under OR fallback (a hit covering more of the
    /// query sorts above one covering less) and lets an agent see which candidates were the
    /// broadest matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terms_matched: Option<usize>,
    /// Total distinct query terms, the denominator for [`Self::terms_matched`]. Present under the
    /// same condition (OR fallback, body tier); `None` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terms_total: Option<usize>,
}

/// How a search response degraded from strict AND matching. Only one variant exists today
/// (`Or`); modeled as an enum rather than a bare bool so a future degradation mode (e.g. a stemmed
/// retry) has a place to land without renaming the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fallback {
    /// The AND pass (all terms required) returned zero hits across both tiers, so the same
    /// tokens were rerun OR-joined and these are the OR results instead.
    Or,
}

/// Roll-up of enrichment gaps touching a search response, populated by
/// [`crate::db::Db::unenriched_counts`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct Unenriched {
    /// Un-enriched (`summary IS NULL`) rows among the returned hits.
    pub in_results: usize,
    /// Un-enriched rows across the whole catalog, regardless of whether they appear in this
    /// response.
    pub in_catalog: usize,
}

/// The full response of [`crate::db::Db::search`]: ranked hits plus the AND->OR fallback flag and
/// the enrichment-gap counts. Replaces a bare `Vec<SearchHit>` so both signals have somewhere to
/// live in the response (see the design doc's Data Model section).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct SearchResults {
    pub count: usize,
    pub results: Vec<SearchHit>,
    /// Present only when the AND pass found nothing and these are OR-fallback results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Fallback>,
    pub unenriched: Unenriched,
    /// True when the hit list was cut short to keep the serialized response under the search
    /// response char cap (`SEARCH_RESPONSE_MAX_CHARS` in `db.rs`). Whole hits are dropped from the
    /// END of the list, never split, so `count` and `results` always agree. Always present (a plain
    /// `bool`, matching the sibling `session_grep` / `session_read` top-level `truncated` flag)
    /// rather than an Option-and-skipped field, so a reader never has to infer completeness.
    pub truncated: bool,
}

/// Metadata filters for `ls` (no full-text component). All fields optional / additive.
#[derive(Debug, Clone, Default)]
pub struct Filters {
    /// Substring match against the persisted `<org>/<repo>` attribution (e.g. `clyde` or
    /// `tatari-tv/clyde`), never against cwd / project_dir.
    pub repo: Option<String>,
    /// Only sessions modified at or after this instant.
    pub since: Option<Timestamp>,
    /// Only sessions modified at or before this instant (Phase 3, `report` M2 session-level
    /// windowing: `since <= s.modified <= until`). `None` leaves the window open-ended, matching
    /// today's `since`-only behavior.
    pub until: Option<Timestamp>,
    /// Require this tag.
    pub tag: Option<String>,
    /// Substring match against the model id.
    pub model: Option<String>,
    /// Include archived (TTL-reaped) sessions. Default excludes them.
    pub include_archived: bool,
    /// Cap on rows returned (most-recent first).
    pub limit: Option<usize>,
    /// Only sessions whose id is in this set. `None` means no filter; an empty set matches nothing.
    /// Applied before `limit`, so a cap can never drop a member for a newer non-member.
    pub session_ids: Option<Vec<String>>,
}

/// One session's catalog row plus its RAW `efficiency_json` / `outcome_json` blobs and the three
/// indexed scalars, as returned by the Phase 3 bulk read ([`crate::db::Db::catalog`]). The blobs are
/// opaque strings -- `sessions` never depends on `efficiency` (would be a cycle: `efficiency` already
/// depends on `sessions` to persist), so the caller (`report`, Phase 4) parses them with its own
/// imported types. `None` on either blob means the session has not yet been reindexed; a reindexed
/// session with no observed outcome stores an all-empty `outcome_json` object, distinct from `None`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct CatalogEntry {
    pub record: SessionRecord,
    /// The full nested `SessionEfficiency` blob (schema v6/v8 shape), kebab-case JSON.
    pub efficiency_json: Option<String>,
    /// The per-session `Outcomes` blob (schema v8), kebab-case JSON.
    pub outcome_json: Option<String>,
    /// `aggregate.cache-read-share`; `None` for a zero-token scope or an un-reindexed session.
    pub cache_read_share: Option<f64>,
    /// `aggregate.raw.tool-errors`; `None` for an un-reindexed session.
    pub tool_errors: Option<i64>,
    /// `aggregate.raw.cost-usd`; `None` for an un-reindexed session.
    pub cost_usd: Option<f64>,
}

/// One un-annotated catalog row plus the three path fields the pricing resolver needs.
///
/// Returned by `Db::sessions_missing_efficiency` so the efficiency backfill resolves each row's
/// bytes live-or-staged (`common::scan::pricing_files`) instead of walking the whole projects tree
/// and filtering it down to the candidate ids. Archived rows are INCLUDED: `archived` records that
/// the live transcript was reaped, never that the session cost nothing, and the staged copy is
/// exactly what it is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EfficiencyCandidate {
    pub session_id: String,
    pub transcript_path: PathBuf,
    pub project_dir: String,
    pub staged_path: Option<PathBuf>,
    /// The aggregate token total (`input + output + cache read + both cache writes`) the row's stored
    /// efficiency blob accounts for, or `None` when the row has no blob. A stored blob predates
    /// per-day buckets; it is offered for recompute, but its accounting is the fallback: when the
    /// bytes are gone, a file fails to extract, or the recompute sees FEWER tokens than this (a staged
    /// copy taken before the session ended), the old blob stays and the row is never counted
    /// unrecoverable.
    pub stored_tokens: Option<u64>,
    /// Whether the stored blob carries `aggregate.raw."skill-calls"`, the marker of a blob written
    /// under the group-wide usage dedupe. The keep-blob guard picks its comparison basis from this:
    /// a blob without it was priced per file, so it is compared against the recompute's per-file
    /// figure, never against the (always smaller) group-wide one. `false` for a row with no blob.
    pub stored_has_skill_calls: bool,
}

impl EfficiencyCandidate {
    /// `true` when the row already carries an efficiency blob (see [`Self::stored_tokens`]).
    pub fn has_blob(&self) -> bool {
        self.stored_tokens.is_some()
    }
}

/// Counts from a reindex pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct ReindexStats {
    pub scanned: usize,
    pub upserted: usize,
    pub skipped_unchanged: usize,
    /// Sessions that needed a re-parse but whose per-session lock a running `clyde session move`
    /// held: left alone this pass, picked up by a later one.
    pub skipped_locked: usize,
    /// Rows whose transcript was byte-identical but whose parse-derived columns were stale
    /// (`parse_version` below `session::PARSE_VERSION`), filled by the narrow `Db::set_parse_derived_many`
    /// write. Its own count, not folded into `upserted`, so a one-time backfill run is legible rather
    /// than reading as a mass content change: the transcripts did not change, only columns DERIVED from
    /// them were brought up to the current parser. That covers both filling a column that was never
    /// stored (`activity_at`, v1) and re-deriving one whose rule changed (`title`, v2).
    pub backfilled: usize,
    pub archived: usize,
}

/// Per-session outcome from an enrichment pass -- also the per-session row `--dry-run` prints so
/// the operator can inspect the gate's decisions before the first off-machine call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct EnrichDetail {
    pub session_id: String,
    /// `work` / `personal` -- the routing classification.
    pub scope: String,
    /// Whether this session's content would be (dry-run) / was (live) sent off-machine.
    pub would_send: bool,
    /// Secret shapes stripped from the payload (0 when none, `None` when no payload was built).
    pub redaction_count: Option<usize>,
    /// Size of the redacted payload in bytes (`None` when no payload was built).
    pub payload_bytes: Option<usize>,
    /// Terminal status for this session: `ok` / `skipped-personal` / `skipped-empty` / `failed` /
    /// `would-enrich` (dry-run).
    pub status: String,
}

/// Counts from an enrichment sweep (Phase 2). The off-machine send gate's tally.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct EnrichStats {
    /// Sessions that matched the selection predicate and were considered.
    pub considered: usize,
    /// Work-scoped sessions successfully enriched (`ok`).
    pub enriched: usize,
    /// Personal-scoped sessions skipped by the routing invariant (never sent to the work account).
    pub skipped_personal: usize,
    /// Sessions with no high-signal body to summarize.
    pub skipped_empty: usize,
    /// Sessions whose enrichment call failed (recorded for bounded retry).
    pub failed: usize,
    /// Dry-run only: work-scoped, non-empty sessions that *would* be sent.
    pub would_enrich: usize,
    /// Total secret shapes stripped across all built payloads.
    pub redactions: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// True when this was a `--dry-run` (no off-machine calls were made).
    pub dry_run: bool,
    /// Per-session decisions (always populated for dry-run; empty otherwise).
    pub details: Vec<EnrichDetail>,
}

/// Roll-up of enrichment state across the whole catalog, for `clyde session doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct EnrichSummary {
    pub total: usize,
    pub enriched: usize,
    pub never_enriched: usize,
    pub skipped_personal: usize,
    pub skipped_empty: usize,
    pub failed: usize,
    /// Most recent successful enrichment across all sessions (the last-successful-sweep probe).
    #[serde(with = "common::time::rfc3339::option")]
    pub last_enriched_at: Option<Timestamp>,
}

/// Counts from a staging sweep (Phase 1.5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct StageStats {
    /// Sessions that matched the dormancy filter and were considered for staging.
    pub considered: usize,
    /// Sessions for which at least one transcript file was (re)copied.
    pub staged: usize,
    /// Sessions already up to date (staged copy current with the live transcript).
    pub up_to_date: usize,
    /// Total transcript files copied across all staged sessions.
    pub files_copied: usize,
}
