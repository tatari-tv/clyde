//! The report artifact (`schema-version: 4`) and the builder that shapes it from catalog-sourced
//! sessions (Phase 4, `docs/design/2026-07-24-report-collect-once-render-from-data.md`; v3 adds
//! per-day per-model buckets, `docs/design/2026-10-10-report-html-dashboard.md`; v4 adds skill and
//! MCP call counts, `docs/design/2026-10-11-report-workload-calls.md`).
//!
//! Collect no longer scans JSONL. It reads a window from `sessions.db` (session rows + the RAW
//! `efficiency_json` / `outcome_json` blobs), parses the blobs with `efficiency`'s own types, and
//! shapes them into [`CollectedSession`]s; [`build_report`] turns those into a v2 [`Report`]. So
//! this builder is pure over [`CollectedSession`] (no filesystem, no SQLite), and `run_collect`
//! (`lib.rs`) owns the DB read and blob parse.
//!
//! **Window is session-level (M2):** a v2 report windows WHOLE sessions whose catalog row falls in
//! `[since, until]` (on `s.modified`), NOT per-record like the retired JSONL scan. A number that
//! differs from a pre-Phase-4 report for a boundary-straddling session reads as expected; the shift
//! is stated in [`Report::notes`].

use crate::cents::{self, round_cents, to_cents};
use crate::outcome::{self, OutcomeTotals, Outcomes};
use claude_pricing::Pricing;
use common::metrics::{TokenTotals, price};
use common::repo::RepoSource;
use common::time::TimestampExt;
use efficiency::{McpCalls, RawCounters, SessionEfficiency, SubagentEfficiency, WorkloadCost, finalize};
use eyre::{Context, Result, bail};
use jiff::Timestamp;
use jiff::civil::Date;
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Report artifact schema version. v1 (pre-Phase-4) sourced tokens/cost from a JSONL scan and
/// carried no efficiency/agent-type signals; v2 sources everything from the catalog and carries the
/// curated efficiency signal set plus the full per-session efficiency object as passthrough; v3
/// adds each session's per-day per-model buckets ([`SessionEntry::by_day`]), whose cents sum to the
/// session's own, so daily spend lands on the day it was spent; v4 adds each scope's skill and MCP
/// call counts ([`SessionEntry::skill_calls`] / [`SessionEntry::mcp_calls`]), `None` for a session
/// whose catalog blob predates call counting.
pub const SCHEMA_VERSION: u32 = 4;

/// A short line stating the M2 window redefinition, recorded in every v2 report's [`Report::notes`]
/// so a differing count for a boundary session reads as expected (design Phase 4).
pub const WINDOW_NOTE: &str = "window is session-level (M2): whole sessions whose catalog `modified` \
     falls in [since, until]; not per-record like pre-v2 reports, so a boundary-straddling session's \
     numbers can differ from a v1 report.";

/// The residual `agent-type-costs` bucket: the scope's own work, i.e. everything the main session
/// did rather than delegating to a typed subagent. Parenthesized so it can never collide with a real
/// agent type, matching the house precedent [`crate::aggregate::UNATTRIBUTED_ORG`].
pub const MAIN_SESSION_BUCKET: &str = "(main-session)";

/// Bucket key for a subagent the transcript never typed -- kept as its own row rather than dropped,
/// so an untyped subagent's spend is visible instead of silently folding into [`MAIN_SESSION_BUCKET`].
/// Public so render counts an untyped subagent's call under the same key as its cost.
pub const UNKNOWN_AGENT_TYPE: &str = "unknown";

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Report {
    pub schema_version: u32,
    #[serde(with = "common::time::rfc3339")]
    pub generated: Timestamp,
    pub host: String,
    #[serde(with = "common::time::rfc3339")]
    pub since: Timestamp,
    #[serde(with = "common::time::rfc3339")]
    pub until: Timestamp,
    /// `Some(true)` when collect carried catalog outcomes into this report, `Some(false)` for
    /// `--no-outcomes`, `None` on a pre-Phase-4 JSON. The merge coverage rules key on this flag.
    #[serde(default)]
    pub outcomes_enabled: Option<bool>,
    /// Human-facing notes about how the artifact was produced: always the M2 [`WINDOW_NOTE`]; on a
    /// MERGED report, one line per field that could not be merged and was OMITTED (stated, never
    /// silently zeroed, per Phase 4). Free-form so render can surface it.
    #[serde(default)]
    pub notes: Vec<String>,
    pub totals: Totals,
    pub sessions: BTreeMap<String, SessionEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Totals {
    pub sessions: usize,
    /// The sum of every session's spend, in whole cents. ONE source for every total a reader sees:
    /// the header, the outcome bands, the repo/org/model tables and the daily series all add the
    /// same per-session cents, so no two totals on a page can disagree by a rounding cent.
    pub spend_usd: f64,
    #[serde(default)]
    pub untracked_models: Vec<String>,
    pub models: BTreeMap<String, ModelTokens>,
    /// Deduped outcome rollup (global dedupe by sha / PR url across every session). Absent on
    /// pre-Phase-4 JSONs and on a merge that mixes outcomes-capable and incapable inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<OutcomeTotals>,
    /// Report-wide `cache-read-share`, RECOMPUTED as a ratio-of-sums over the union of every
    /// session's raw counters (never an average of per-session shares). `None` when the whole
    /// window has zero assistant tokens. On a MERGED report, recomputed from the unioned counters
    /// carried in each session's `efficiency` passthrough (v2 fields) -- see `merge.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_share: Option<f64>,
    /// Report-wide `tool-error-rate` (`tool_errors / tool_calls`), RECOMPUTED as a ratio-of-sums
    /// over unioned raw counters, never averaged. `None` when the window made no tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_error_rate: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct SessionEntry {
    pub title: Option<String>,
    /// The enrich pass's summary, carried straight through from [`CollectedSession::summary`]
    /// (design Phase 9): the evidence a theme should cite. `None` for an unenriched session, in
    /// which case the prompt falls back to `title` -- see [`crate::render`]'s `enrichment-coverage`
    /// context field for how much of the window this affects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// The enrich pass's topic labels, carried straight through from [`CollectedSession::tags`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub repo: Option<String>,
    /// Which rule resolved [`Self::repo`] (`git-origin` | `known-path` | `files-touched` |
    /// `path-guess`), carried through from the catalog so provenance travels WITH the slug. Absent
    /// when `repo` is absent, and on a pre-v10 artifact merged in (its repos were resolved before
    /// provenance existed, and `attribution` buckets those separately rather than calling them
    /// observed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_source: Option<String>,
    #[serde(with = "common::time::rfc3339")]
    pub begin: Timestamp,
    #[serde(with = "common::time::rfc3339")]
    pub end: Timestamp,
    #[serde(default)]
    pub spend_usd: Option<f64>,
    #[serde(default)]
    pub untracked_models: Vec<String>,
    #[serde(default)]
    pub jsonl_paths: Vec<PathBuf>,
    pub models: BTreeMap<String, ModelTokens>,
    /// The session's tokens and spend by the UTC day they were spent, per model (schema v3). Each
    /// model's cents are its [`ModelTokens::spend_usd`] split across its days by largest remainder,
    /// weighted by what each day's tokens cost at the session's own long-context tier, so a
    /// session's daily cents sum EXACTLY to its spend. Days outside the report window are kept: the
    /// daily chart states them as the out-of-window remainder.
    ///
    /// `None` when the catalog blob carries no buckets (its transcript was gone when the catalog
    /// learned to bucket); such a session is placed on its begin day and the chart says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_day: Option<BTreeMap<Date, BTreeMap<String, DayModel>>>,
    /// Present only when at least one outcome was observed for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<Outcomes>,
    // ---- v2 curated efficiency signals (the render contract's headline set) ----
    /// HEADLINE: cost + tokens attributed to each subagent TYPE (`agent-type -> {tokens, cost-usd}`),
    /// plus the [`MAIN_SESSION_BUCKET`] residual carrying whatever the session did NOT delegate. A
    /// true PARTITION of this scope: every bucket is re-priced from its own `raw.by_model` split with
    /// report's fetched feed, the same basis as `models`/`spend-usd` and `Totals::spend_usd`, so the
    /// buckets sum to the scope's spend and the report's buckets sum to `totals.spend-usd`. Empty
    /// only for a scope with no priced tokens at all.
    #[serde(default)]
    pub agent_type_costs: BTreeMap<String, WorkloadCost>,
    /// `cache-read-share` for this session's aggregate scope; `None` for a zero-token scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_share: Option<f64>,
    /// `tool-error-rate` for the aggregate scope; `None` when the session made no tool calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_error_rate: Option<f64>,
    /// `cache-1h-write-fraction`; `None` when the session wrote no cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_1h_write_fraction: Option<f64>,
    /// Interrupts observed (structured + text markers).
    #[serde(default)]
    pub interrupts: u64,
    /// Context compactions observed.
    #[serde(default)]
    pub compactions: u64,
    /// Tokens/`$` grouped by skill (`attributionSkill`), embedded-priced.
    #[serde(default)]
    pub by_skill: BTreeMap<String, WorkloadCost>,
    /// Tokens/`$` grouped by MCP tool (`attributionMcpTool`), embedded-priced.
    #[serde(default)]
    pub by_mcp: BTreeMap<String, WorkloadCost>,
    /// Skill invocations by skill name (schema v4), straight from the scope's
    /// `RawCounters::skill_calls`. `None` when the catalog blob predates call counting (an
    /// uncounted session), which is NOT the same as `Some(empty)`, a counted session that invoked
    /// no skill. Absent from the JSON when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_calls: Option<BTreeMap<String, u64>>,
    /// MCP invocations and call-to-result time keyed `server__tool` (schema v4). `None` exactly as
    /// for [`Self::skill_calls`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_calls: Option<BTreeMap<String, McpCalls>>,
    // ---- full raw passthrough ----
    /// The full per-session `SessionEfficiency` (aggregate + subagent breakdown + flags), verbatim
    /// from the catalog, so render can evolve to surface any signal without a re-collect. The curated
    /// fields above are promoted from here for convenience. On a `--no-rollup` subagent row this is a
    /// synthetic `SessionEfficiency` whose `aggregate` IS that scope.
    pub efficiency: SessionEfficiency,
}

impl SessionEntry {
    /// Sum of `total` tokens across every model this session used. Shared by `aggregate` (row
    /// rollups) and `render`'s built-in/custom template paths.
    pub fn total_tokens(&self) -> u64 {
        self.models.values().map(|m| m.total).sum()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "kebab-case")]
pub struct ModelTokens {
    pub input: u64,
    pub output: u64,
    pub cache_5m_write: u64,
    pub cache_1h_write: u64,
    pub cache_read: u64,
    pub total: u64,
    #[serde(default)]
    pub spend_usd: Option<f64>,
}

impl ModelTokens {
    pub fn from_totals(model: &str, t: &TokenTotals, pricing: &Pricing) -> Self {
        // Prices LAST: `t` is the fully-accumulated per-model `TokenTotals`; `price`
        // (common/src/metrics.rs) is called exactly once here, on the union, never per-record.
        // `None` (a model absent from `pricing.yml`) is graceful degradation, surfaced downstream
        // via `untracked_models`, never a panic.
        let spend_usd = price(model, &t.as_usage(), pricing).map(round_cents);
        Self {
            input: t.input,
            output: t.output,
            cache_5m_write: t.cache_5m_write,
            cache_1h_write: t.cache_1h_write,
            cache_read: t.cache_read,
            total: t.total,
            spend_usd,
        }
    }
}

/// One model's tokens and allocated spend on one day of one session.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct DayModel {
    pub input: u64,
    pub output: u64,
    pub cache_5m_write: u64,
    pub cache_1h_write: u64,
    pub cache_read: u64,
    /// This day's share of the model's session spend, whole cents. Zero for an unpriced model.
    pub spend_cents: i64,
}

impl DayModel {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_5m_write + self.cache_1h_write + self.cache_read
    }
}

/// One session's fully-parsed catalog data -- the input to [`build_report`]. `run_collect`
/// (`lib.rs`) builds these from `sessions::CatalogEntry` rows (parsing the raw `efficiency_json` /
/// `outcome_json` blobs with `efficiency`'s types). Keeping the builder over this struct rather than
/// over SQLite rows keeps `report.rs` pure and unit-testable.
#[derive(Debug, Clone)]
pub struct CollectedSession {
    pub session_id: String,
    pub title: Option<String>,
    /// The enrich pass's own digest of the transcript (head + tail up to 500K chars), `None` until
    /// enrichment runs (design Phase 9, "Systemic property"). This is the evidence a theme should
    /// cite -- `title` is Claude Code's `ai-title`, resolved from the session's OPENING exchange
    /// alone (`session/src/model.rs:64`, `ai_title -> first_prompt -> command_name`), so it names
    /// what the session started with, not what it did.
    pub summary: Option<String>,
    /// The enrich pass's topic labels; empty when the session was never enriched or tagged.
    pub tags: Vec<String>,
    /// The PERSISTED catalog attribution (schema v10), not a collect-time resolution.
    pub repo: Option<String>,
    /// Which rule produced `repo`; `None` exactly when `repo` is `None`.
    pub repo_source: Option<RepoSource>,
    pub begin: Timestamp,
    pub end: Timestamp,
    pub jsonl_paths: Vec<PathBuf>,
    /// Parsed from the catalog's `efficiency_json` (Phase 2 shape): the whole-session `aggregate`
    /// drives tokens/cost/curated signals; `subagents` drives agent-type attribution.
    pub efficiency: SessionEfficiency,
    /// Parsed from the catalog's `outcome_json`; `None` when extraction observed nothing (a stored
    /// all-empty object collapses to `None` here) or when the report is `--no-outcomes`.
    pub outcomes: Option<Outcomes>,
}

/// Build the pretty-printed report JSON and the session count, without performing any I/O. Shared by
/// the file-output path ([`write_json`]) and the stdout-streaming path so both emit byte-identical
/// JSON.
#[allow(clippy::too_many_arguments)]
pub fn build_json(
    sessions: &[CollectedSession],
    since: Timestamp,
    until: Timestamp,
    host: &str,
    pricing: &Pricing,
    outcomes_enabled: bool,
    no_rollup: bool,
    extra_notes: &[String],
) -> Result<(String, usize)> {
    debug!(
        "report::build_json: sessions={} since={} until={} host={} outcomes-enabled={} no-rollup={}",
        sessions.len(),
        since,
        until,
        host,
        outcomes_enabled,
        no_rollup
    );
    let report = build_report(
        sessions,
        since,
        until,
        host,
        pricing,
        outcomes_enabled,
        no_rollup,
        extra_notes,
    )?;
    let json = serde_json::to_string_pretty(&report).context("failed to serialize report to JSON")?;
    Ok((json, report.totals.sessions))
}

#[allow(clippy::too_many_arguments)]
pub fn write_json(
    path: &Path,
    sessions: &[CollectedSession],
    since: Timestamp,
    until: Timestamp,
    host: &str,
    pricing: &Pricing,
    outcomes_enabled: bool,
    no_rollup: bool,
    extra_notes: &[String],
) -> Result<usize> {
    debug!(
        "report::write_json: path={} sessions={} since={} until={} host={} outcomes-enabled={} no-rollup={}",
        path.display(),
        sessions.len(),
        since,
        until,
        host,
        outcomes_enabled,
        no_rollup
    );

    let (json, count) = build_json(
        sessions,
        since,
        until,
        host,
        pricing,
        outcomes_enabled,
        no_rollup,
        extra_notes,
    )?;

    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("failed to create output dir {}", dir.display()))?;

    // Atomic write: temp in the target's own dir, flush, rename over -- a torn write never leaves a
    // truncated report, and (Phase 4 fail-closed) collect only reaches here on a fully-built report.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("failed to create temp file in {}", dir.display()))?;
    {
        use std::io::Write;
        tmp.write_all(json.as_bytes())
            .context("failed to write JSON to temp file")?;
        tmp.flush().context("failed to flush temp file")?;
    }
    tmp.persist(path)
        .with_context(|| format!("failed to atomically rename temp file to {}", path.display()))?;

    Ok(count)
}

/// Shape a window of collected sessions into a v2 [`Report`].
///
/// Fallible since Phase 5 (design `2026-07-26-report-story-fidelity.md`): `agent-type-costs` is now
/// a partition of each scope's spend, and a subagent whose token split does not fit inside its
/// session's aggregate means the efficiency fold invariant broke. That is an impossible state, so it
/// aborts the report loudly rather than clamping to zero and publishing rows that sum ABOVE
/// `totals.spend-usd` with no explanation.
#[allow(clippy::too_many_arguments)]
pub fn build_report(
    sessions: &[CollectedSession],
    since: Timestamp,
    until: Timestamp,
    host: &str,
    pricing: &Pricing,
    outcomes_enabled: bool,
    no_rollup: bool,
    extra_notes: &[String],
) -> Result<Report> {
    debug!(
        "report::build_report: sessions={} host={} outcomes-enabled={} no-rollup={}",
        sessions.len(),
        host,
        outcomes_enabled,
        no_rollup
    );
    let mut entries: BTreeMap<String, SessionEntry> = BTreeMap::new();
    let mut untracked: BTreeSet<String> = BTreeSet::new();

    // The report-wide raw counter union, taken ONCE per session from its aggregate scope (never
    // per-emitted-row), so the totals are view-independent: `--no-rollup` explodes the presentation
    // into per-subagent rows but the report-wide totals still reflect each session exactly once.
    let mut grand = RawCounters::default();

    for s in sessions {
        grand.merge(&s.efficiency.aggregate.raw);
        for (key, entry) in expand_entries(s, pricing, outcomes_enabled, no_rollup)? {
            for name in &entry.untracked_models {
                untracked.insert(name.clone());
            }
            entries.insert(key, entry);
        }
    }

    // Totals.models + spend: price LAST over the unioned per-model `TokenTotals` (ratio/price of the
    // sum, never a sum of priced values -- the Aggregation invariant applied to money). Zero-token
    // models are dropped here too ([`has_tokens`]), so a model absent from every session's `models`
    // never resurfaces in the report-wide union either.
    // Totals.models: tokens from the unioned per-model `TokenTotals`, spend as the SUM of each
    // session's own per-model cents. Pricing the window-wide union would select the long-context
    // tier on a month's worth of input, a figure no session ever saw, and the model rows would then
    // disagree with the session rows they summarize. Zero-token models are dropped here too
    // ([`has_tokens`]), so a model absent from every session's `models` never resurfaces.
    let mut model_cents: BTreeMap<&str, i64> = BTreeMap::new();
    for entry in entries.values() {
        for (model, mt) in &entry.models {
            if let Some(spend) = mt.spend_usd {
                *model_cents.entry(model.as_str()).or_default() += to_cents(spend);
            }
        }
    }
    let totals_model_entries: BTreeMap<String, ModelTokens> = grand
        .by_model
        .iter()
        .filter(|(_, t)| has_tokens(t))
        .map(|(m, t)| {
            let mut row = ModelTokens::from_totals(m, t, pricing);
            row.spend_usd = model_cents.get(m.as_str()).map(|c| cents::to_dollars(*c));
            (m.clone(), row)
        })
        .collect();
    let totals_spend = cents::to_dollars(session_cents_total(entries.values()));

    // Report-wide derived ratios: RECOMPUTE from the unioned counters (ratio-of-sums), never average
    // the per-session shares.
    let grand_signals = finalize(grand);

    let outcomes_rollup = if outcomes_enabled {
        Some(outcome::rollup(entries.values().map(|e| e.outcomes.as_ref())))
    } else {
        None
    };

    let totals = Totals {
        sessions: entries.len(),
        spend_usd: round_cents(totals_spend),
        untracked_models: untracked.into_iter().collect(),
        models: totals_model_entries,
        outcomes: outcomes_rollup,
        cache_read_share: grand_signals.cache_read_share,
        tool_error_rate: grand_signals.tool_error_rate,
    };

    Ok(Report {
        schema_version: SCHEMA_VERSION,
        generated: Timestamp::now(),
        host: host.to_string(),
        since,
        until,
        outcomes_enabled: Some(outcomes_enabled),
        // The M2 window note, then any caller-supplied disclosure (today: the count of sessions in
        // the window whose transcripts are gone, so a partial total is never read as a complete one).
        // `notes` is the "stated, never silently zeroed" channel, so anything excluded from `totals`
        // has to arrive here or the exclusion is invisible.
        notes: std::iter::once(WINDOW_NOTE.to_string())
            .chain(extra_notes.iter().cloned())
            .collect(),
        totals,
        sessions: entries,
    })
}

/// The sum of the given entries' spend in whole cents: THE headline. Unpriced entries add zero.
pub(crate) fn session_cents_total<'a>(entries: impl Iterator<Item = &'a SessionEntry>) -> i64 {
    entries.map(|e| e.spend_usd.map_or(0, to_cents)).sum()
}

/// Expand one collected session into the `(key, SessionEntry)` rows it contributes to the report.
///
/// Default (rollup): exactly one row keyed by session id, carrying the whole-session aggregate and
/// the full `SessionEfficiency` (with its `subagents` breakdown) as passthrough.
///
/// `--no-rollup`: a VIEW over `subagents` (the catalog already holds the canonical rollup, so this is
/// never a re-fold). The session is decomposed WITHOUT overlap into one row per subagent (keyed
/// `<sid>/<agent-id>`) plus a parent-residual row (keyed `<sid>`) computed by subtracting every
/// subagent's raw counters from the aggregate. The parts sum to the aggregate on tokens/cost/models,
/// so downstream by-org/by-repo/by-day/totals never double-count. The residual's turn-duration and
/// compaction SAMPLES are not recoverable (the aggregate concatenated them), so the residual row's
/// percentile/compaction signals are absent -- documented in the implementation notes.
fn expand_entries(
    s: &CollectedSession,
    pricing: &Pricing,
    outcomes_enabled: bool,
    no_rollup: bool,
) -> Result<Vec<(String, SessionEntry)>> {
    let session_outcomes = if outcomes_enabled { s.outcomes.clone() } else { None };

    if !no_rollup {
        let entry = entry_from_scope(
            s,
            &s.efficiency.aggregate.raw,
            s.efficiency.clone(),
            session_outcomes,
            pricing,
        )?;
        return Ok(vec![(s.session_id.clone(), entry)]);
    }

    let mut out: Vec<(String, SessionEntry)> = Vec::new();

    // Parent residual = aggregate − Σ subagents (non-overlapping decomposition).
    let residual_raw = subtract_subagents(&s.efficiency.aggregate.raw, &s.efficiency.subagents);
    // Emit the parent-residual row when it carries token activity OR when the session has outcomes:
    // session-level outcomes attach ONLY to this row (subagent rows carry none), so suppressing it on
    // a fully-subagent-attributed session (empty residual) would silently drop that session's
    // outcomes from both the per-session `outcomes` field and `Totals.outcomes`.
    if scope_is_nonempty(&residual_raw) || session_outcomes.is_some() {
        let residual_eff = SessionEfficiency {
            session_id: s.session_id.clone(),
            aggregate: finalize(residual_raw.clone()),
            subagents: Vec::new(),
            flags: s.efficiency.flags.clone(),
        };
        // Session-level outcomes attach to the parent-residual row (they are not subagent-scoped).
        let entry = entry_from_scope(s, &residual_raw, residual_eff, session_outcomes, pricing)?;
        out.push((s.session_id.clone(), entry));
    }

    for sub in &s.efficiency.subagents {
        let sub_eff = SessionEfficiency {
            session_id: sub.agent_id.clone(),
            aggregate: sub.signals.clone(),
            subagents: vec![sub.clone()],
            flags: Vec::new(),
        };
        let key = format!("{}/{}", s.session_id, sub.agent_id);
        // Subagent rows carry no outcomes (outcomes are session-level; see the residual row above).
        let entry = entry_from_scope(s, &sub.signals.raw, sub_eff, None, pricing)?;
        out.push((key, entry));
    }

    Ok(out)
}

/// Build a [`SessionEntry`] for one SCOPE (a whole-session aggregate, a subagent, or a parent
/// residual). `raw` is that scope's raw counters (drives models + curated signals); `efficiency` is
/// the passthrough object whose `aggregate` IS this scope.
fn entry_from_scope(
    s: &CollectedSession,
    raw: &RawCounters,
    efficiency: SessionEfficiency,
    outcomes: Option<Outcomes>,
    pricing: &Pricing,
) -> Result<SessionEntry> {
    let (models, spend_usd, untracked_models) = price_models(&raw.by_model, pricing);
    let by_day = day_buckets(&efficiency.session_id, raw, &models, s.begin, pricing);
    let agent_type_costs = agent_type_costs(&s.session_id, raw, &efficiency.subagents, pricing)?;
    let signals = &efficiency.aggregate;
    Ok(SessionEntry {
        title: s.title.clone(),
        summary: s.summary.clone(),
        tags: s.tags.clone(),
        repo: s.repo.clone(),
        repo_source: s.repo_source.map(|src| src.as_str().to_string()),
        begin: s.begin,
        end: s.end,
        spend_usd,
        untracked_models,
        jsonl_paths: s.jsonl_paths.clone(),
        models,
        by_day,
        outcomes,
        agent_type_costs,
        cache_read_share: signals.cache_read_share,
        tool_error_rate: signals.tool_error_rate,
        cache_1h_write_fraction: signals.cache_1h_write_fraction,
        interrupts: raw.interrupts_structured + raw.interrupts_text,
        compactions: raw.compactions.len() as u64,
        by_skill: raw.by_skill.clone(),
        by_mcp: raw.by_mcp_tool.clone(),
        skill_calls: raw.skill_calls.clone(),
        mcp_calls: raw.mcp_calls.clone(),
        efficiency,
    })
}

/// A scope's per-day per-model buckets with its spend allocated across them ([`SessionEntry::by_day`]),
/// or `None` when the blob carries no buckets for tokens it does have.
///
/// Per model, the session's cents (`models[m].spend-usd`) are split over the model's days by
/// [`cents::apportion`], weighted by each day's tokens costed at the SESSION's tier: the long-context
/// decision belongs to the whole model total, and costing a day alone at its own (smaller) tier
/// would weigh days by a price nobody paid. A model priced but missing from every day (a blob that
/// broke the bucket invariant) puts its cents on the begin day, so the cents still sum.
fn day_buckets(
    scope_id: &str,
    raw: &RawCounters,
    models: &BTreeMap<String, ModelTokens>,
    begin: Timestamp,
    pricing: &Pricing,
) -> Option<BTreeMap<Date, BTreeMap<String, DayModel>>> {
    if raw.by_day.is_empty() && raw.total_tokens() > 0 {
        debug!("report::day_buckets: scope={scope_id} has tokens and no buckets (pre-v15 blob)");
        return None;
    }
    let begin_day = begin.utc_date();
    let mut out: BTreeMap<Date, BTreeMap<String, DayModel>> = BTreeMap::new();
    for (day, by_model) in &raw.by_day {
        for (model, t) in by_model.iter().filter(|(_, t)| has_tokens(t)) {
            out.entry(*day).or_default().insert(
                model.clone(),
                DayModel {
                    input: t.input,
                    output: t.output,
                    cache_5m_write: t.cache_5m_write,
                    cache_1h_write: t.cache_1h_write,
                    cache_read: t.cache_read,
                    spend_cents: 0,
                },
            );
        }
    }
    for (model, mt) in models {
        let cents = mt.spend_usd.map_or(0, to_cents);
        if cents == 0 {
            continue;
        }
        let days: Vec<Date> = out
            .iter()
            .filter(|(_, by_model)| by_model.contains_key(model))
            .map(|(day, _)| *day)
            .collect();
        if days.is_empty() {
            warn!(
                "report::day_buckets: scope={scope_id} model `{model}` has spend but no day bucket; \
                 placing its cents on the begin day {begin_day}"
            );
            out.entry(begin_day)
                .or_default()
                .entry(model.clone())
                .or_default()
                .spend_cents += cents;
            continue;
        }
        let tier_input = mt.input + mt.cache_5m_write + mt.cache_1h_write + mt.cache_read;
        let rates = pricing.lookup(model);
        let weights: Vec<f64> = days
            .iter()
            .map(|day| {
                let bucket = &out[day][model];
                let usage = claude_pricing::TokenUsage {
                    input_tokens: bucket.input,
                    output_tokens: bucket.output,
                    cache_5m_write_tokens: bucket.cache_5m_write,
                    cache_1h_write_tokens: bucket.cache_1h_write,
                    cache_read_tokens: bucket.cache_read,
                };
                match rates {
                    Some(r) => claude_pricing::calculate_cost_at_tier(r, &usage, tier_input),
                    None => bucket.total() as f64,
                }
            })
            .collect();
        for (day, share) in days.iter().zip(cents::apportion(cents, &weights)) {
            if let Some(bucket) = out.get_mut(day).and_then(|m| m.get_mut(model)) {
                bucket.spend_cents = share;
            }
        }
    }
    debug!(
        "report::day_buckets: scope={scope_id} days={} models={}",
        out.len(),
        models.len()
    );
    Some(out)
}

/// A model carries no tokens in any field (`<synthetic>`, an internal Claude Code artifact, is the
/// live case: design `2026-07-26-report-story-fidelity.md`, defect 5). It consumed nothing, so it
/// is dropped entirely rather than kept as a `$0` / `(untracked)` row -- the alternative fires the
/// "the total above understates actual spend" warning on every single run for a model that never
/// spent a token (Resolved Decisions, "zero-token models are dropped from `totals.models`").
///
/// The same predicate governs [`agent_type_costs`]: a bucket that consumed nothing is a meaningless
/// `$0.00` row in a finance-facing table, whether it is keyed by model or by agent type.
fn has_tokens(t: &TokenTotals) -> bool {
    t.total != 0
}

/// A subagent that consumed something under [`has_tokens`]: the rule that decides whether its type
/// gets a bucket in [`agent_type_costs`], so render counts a call for exactly the subagents that put
/// cost on a row. A zero-token subagent is no call and no row.
pub(crate) fn subagent_has_tokens(sub: &SubagentEfficiency) -> bool {
    sub.signals.raw.by_model.values().any(has_tokens)
}

/// Price a per-model `TokenTotals` map into `ModelTokens`, returning the priced map, the session's
/// summed spend (`None` when NOTHING priced), and the list of models absent from `pricing.yml`.
/// Zero-token models are filtered out before pricing ([`has_tokens`]), so they never reach either
/// the returned map or the untracked list -- a genuinely unpriced model still lands in `untracked`
/// as long as it carries at least one token.
fn price_models(
    by_model: &BTreeMap<String, TokenTotals>,
    pricing: &Pricing,
) -> (BTreeMap<String, ModelTokens>, Option<f64>, Vec<String>) {
    let models: BTreeMap<String, ModelTokens> = by_model
        .iter()
        .filter(|(_, t)| has_tokens(t))
        .map(|(m, t)| (m.clone(), ModelTokens::from_totals(m, t, pricing)))
        .collect();
    let mut priced_sum = 0.0_f64;
    let mut priced_count = 0usize;
    let mut untracked: Vec<String> = Vec::new();
    for (name, mt) in &models {
        match mt.spend_usd {
            Some(v) => {
                priced_sum += v;
                priced_count += 1;
            }
            None => untracked.push(name.clone()),
        }
    }
    let spend_usd = if priced_count == 0 {
        None
    } else {
        Some(round_cents(priced_sum))
    };
    (models, spend_usd, untracked)
}

/// Partition ONE scope's tokens + `$` across the subagent TYPES that spent them, plus the
/// [`MAIN_SESSION_BUCKET`] residual for whatever the scope did NOT delegate.
///
/// This is the headline `agent-type-costs`, and since Phase 5 it is a true partition rather than a
/// subagent-only footnote (design `2026-07-26-report-story-fidelity.md`, defect 4). Two changes make
/// it one:
///
/// - Each bucket is priced from its own `raw.by_model` split through the caller's FETCHED
///   [`Pricing`], the same basis [`Totals::spend_usd`] uses. The catalog's scalar `cost_usd` is
///   embedded-priced by design (`efficiency/src/metrics.rs:130-138`) and is deliberately left alone:
///   report re-prices at read time instead of changing what the catalog persists.
/// - The residual `by_model(scope) - Σ by_model(subagents)` becomes its own row, so a session that
///   spawned no subagent still accounts for every dollar it spent.
///
/// Untyped subagents keep their own [`UNKNOWN_AGENT_TYPE`] row rather than being dropped or folded
/// into the residual, PROVIDED they consumed something: a zero-token bucket is dropped here the same
/// way [`price_models`] drops a zero-token model. An unpriced model contributes its tokens and no
/// `$` (the scope's `untracked-models` already names it), exactly as [`price_models`] treats the
/// same model.
fn agent_type_costs(
    session_id: &str,
    raw: &RawCounters,
    subagents: &[SubagentEfficiency],
    pricing: &Pricing,
) -> Result<BTreeMap<String, WorkloadCost>> {
    debug!(
        "report::agent_type_costs: session-id={session_id} subagents={} scope-models={}",
        subagents.len(),
        raw.by_model.len()
    );

    // Bucket the subagents' per-model splits by type, accumulating the union alongside so the
    // residual is one subtraction rather than one per subagent.
    let mut buckets: BTreeMap<String, BTreeMap<String, TokenTotals>> = BTreeMap::new();
    let mut attributed: BTreeMap<String, TokenTotals> = BTreeMap::new();
    for sub in subagents {
        let key = sub.agent_type.clone().unwrap_or_else(|| UNKNOWN_AGENT_TYPE.to_string());
        let bucket = buckets.entry(key).or_default();
        for (model, totals) in &sub.signals.raw.by_model {
            bucket.entry(model.clone()).or_default().merge(totals);
            attributed.entry(model.clone()).or_default().merge(totals);
        }
    }

    check_fold_invariant(session_id, &raw.by_model, &attributed)?;

    let mut residual = raw.by_model.clone();
    subtract_token_totals(&mut residual, &attributed);
    if !residual.is_empty() {
        buckets.insert(MAIN_SESSION_BUCKET.to_string(), residual);
    }

    // A bucket that consumed nothing is not part of the cost story -- the same rule Phase 6 applied
    // to `totals.models` via [`has_tokens`], now covering this partition too. The live case is an
    // `unknown` agent-type row at `$0.00` / 0 tokens on the 1,523-session window: an untyped
    // subagent whose per-model split is all zeroes. Dropping it cannot move the partition sum,
    // because a zero-token bucket prices to `$0.00`.
    let before = buckets.len();
    for by_model in buckets.values_mut() {
        by_model.retain(|_, t| has_tokens(t));
    }
    buckets.retain(|_, by_model| !by_model.is_empty());

    let out: BTreeMap<String, WorkloadCost> = buckets
        .into_iter()
        .map(|(name, by_model)| (name, price_bucket(&by_model, pricing)))
        .collect();
    debug!(
        "report::agent_type_costs: session-id={session_id} buckets={} zero-token-dropped={} main-session={}",
        out.len(),
        before - out.len(),
        out.contains_key(MAIN_SESSION_BUCKET)
    );
    Ok(out)
}

/// Price one agent-type bucket's per-model token split, summing `$` LAST over the accumulated
/// `TokenTotals` (the Aggregation invariant: price the sum, never sum priced values). Nothing is
/// rounded here -- rounding per bucket would let the partition drift from `totals.spend-usd` by a
/// cent per row, and the display layer rounds once at the end anyway.
fn price_bucket(by_model: &BTreeMap<String, TokenTotals>, pricing: &Pricing) -> WorkloadCost {
    let mut out = WorkloadCost::default();
    for (model, totals) in by_model {
        out.tokens += totals.total;
        if let Some(usd) = price(model, &totals.as_usage(), pricing) {
            out.cost_usd += usd;
        }
    }
    out
}

/// Check the efficiency fold invariant BEFORE taking the residual: `aggregate = parent-own + every
/// subagent` (`efficiency/src/fold.rs:95-99`, an exact integer union), so every model a subagent used
/// must appear in the scope's own split carrying at least the subagent's tokens.
///
/// This has to be loud. [`subtract_token_totals`] clamps every field at zero, so a broken invariant
/// would subtract to nothing, silently shrink the residual, and leave the agent-type rows summing
/// ABOVE `totals.spend-usd` with no trace of why. The impossible state aborts the report instead,
/// naming the session and the model so the operator can reindex exactly that session.
fn check_fold_invariant(
    session_id: &str,
    scope: &BTreeMap<String, TokenTotals>,
    attributed: &BTreeMap<String, TokenTotals>,
) -> Result<()> {
    for (model, sub) in attributed {
        let Some(agg) = scope.get(model) else {
            bail!(
                "session {session_id}: subagent model `{model}` is absent from the session's own \
                 per-model token split. The efficiency fold invariant (aggregate = parent + every \
                 subagent) is broken, so agent-type costs cannot partition this session. Re-run \
                 `clyde session reindex` to rebuild this session's efficiency, then re-collect."
            );
        };
        if sub.input > agg.input
            || sub.output > agg.output
            || sub.cache_5m_write > agg.cache_5m_write
            || sub.cache_1h_write > agg.cache_1h_write
            || sub.cache_read > agg.cache_read
        {
            bail!(
                "session {session_id}: subagent tokens for model `{model}` ({} total) exceed the \
                 session's own total for it ({}). The efficiency fold invariant (aggregate = parent \
                 + every subagent) is broken, so agent-type costs cannot partition this session. \
                 Re-run `clyde session reindex` to rebuild this session's efficiency, then \
                 re-collect.",
                sub.total,
                agg.total
            );
        }
    }
    Ok(())
}

/// `true` when a residual scope has any real activity (tokens, turns, or a skill/MCP call), so an
/// all-zero residual (a session whose entire spend was in subagents) does not emit an empty parent
/// row, while a call-only residual is kept.
fn scope_is_nonempty(raw: &RawCounters) -> bool {
    let any_skill_call = raw.skill_calls.as_ref().is_some_and(|m| m.values().any(|&n| n > 0));
    let any_mcp_call = raw.mcp_calls.as_ref().is_some_and(|m| m.values().any(|c| c.calls > 0));
    raw.total_tokens() > 0 || raw.turns > 0 || any_skill_call || any_mcp_call
}

/// Parent-residual raw counters = `aggregate − Σ subagents`. Additive scalar counters and the
/// key-wise attribution/model maps subtract (saturating, so a rounding/ordering artifact can never
/// underflow); the concatenated turn-duration and compaction SAMPLES cannot be split back out, so
/// the residual carries none (its percentile/compaction signals are then absent, by design). The
/// call maps subtract key-wise too (counts and `total_ms` are sums, so this is exact); `None` on
/// either side makes the residual's map `None`, since an uncounted side leaves the parent's share
/// unknown.
fn subtract_subagents(aggregate: &RawCounters, subs: &[SubagentEfficiency]) -> RawCounters {
    let mut r = aggregate.clone();
    // Cannot attribute concatenated samples to the parent vs a subagent; drop them on the residual.
    r.turn_durations_ms.clear();
    r.compactions.clear();
    for sub in subs {
        let o = &sub.signals.raw;
        r.input_tokens = r.input_tokens.saturating_sub(o.input_tokens);
        r.output_tokens = r.output_tokens.saturating_sub(o.output_tokens);
        r.cache_read_tokens = r.cache_read_tokens.saturating_sub(o.cache_read_tokens);
        r.cache_5m_write_tokens = r.cache_5m_write_tokens.saturating_sub(o.cache_5m_write_tokens);
        r.cache_1h_write_tokens = r.cache_1h_write_tokens.saturating_sub(o.cache_1h_write_tokens);
        r.cost_usd = (r.cost_usd - o.cost_usd).max(0.0);
        r.turns = r.turns.saturating_sub(o.turns);
        r.tool_calls = r.tool_calls.saturating_sub(o.tool_calls);
        r.tool_errors = r.tool_errors.saturating_sub(o.tool_errors);
        r.bash_command_failures = r.bash_command_failures.saturating_sub(o.bash_command_failures);
        r.interrupts_structured = r.interrupts_structured.saturating_sub(o.interrupts_structured);
        r.interrupts_text = r.interrupts_text.saturating_sub(o.interrupts_text);
        r.web_search_requests = r.web_search_requests.saturating_sub(o.web_search_requests);
        r.web_fetch_requests = r.web_fetch_requests.saturating_sub(o.web_fetch_requests);
        r.effort_high = r.effort_high.saturating_sub(o.effort_high);
        r.effort_xhigh = r.effort_xhigh.saturating_sub(o.effort_xhigh);
        subtract_counts(&mut r.model_mix, &o.model_mix);
        subtract_token_totals(&mut r.by_model, &o.by_model);
        for (day, by_model) in &o.by_day {
            if let Some(base) = r.by_day.get_mut(day) {
                subtract_token_totals(base, by_model);
                if base.is_empty() {
                    r.by_day.remove(day);
                }
            }
        }
        subtract_workload(&mut r.by_skill, &o.by_skill);
        subtract_workload(&mut r.by_mcp_tool, &o.by_mcp_tool);
        r.skill_calls = match (r.skill_calls.take(), &o.skill_calls) {
            (Some(mut base), Some(other)) => {
                subtract_counts(&mut base, other);
                Some(base)
            }
            _ => None,
        };
        r.mcp_calls = match (r.mcp_calls.take(), &o.mcp_calls) {
            (Some(mut base), Some(other)) => {
                subtract_mcp_calls(&mut base, other);
                Some(base)
            }
            _ => None,
        };
    }
    r
}

fn subtract_mcp_calls(base: &mut BTreeMap<String, McpCalls>, other: &BTreeMap<String, McpCalls>) {
    for (k, o) in other {
        if let Some(cur) = base.get_mut(k) {
            cur.calls = cur.calls.saturating_sub(o.calls);
            cur.timed = cur.timed.saturating_sub(o.timed);
            cur.total_ms = cur.total_ms.saturating_sub(o.total_ms);
            if cur.calls == 0 {
                base.remove(k);
            }
        }
    }
}

fn subtract_counts(base: &mut BTreeMap<String, u64>, other: &BTreeMap<String, u64>) {
    for (k, v) in other {
        if let Some(cur) = base.get_mut(k) {
            *cur = cur.saturating_sub(*v);
            if *cur == 0 {
                base.remove(k);
            }
        }
    }
}

fn subtract_token_totals(base: &mut BTreeMap<String, TokenTotals>, other: &BTreeMap<String, TokenTotals>) {
    for (k, o) in other {
        if let Some(cur) = base.get_mut(k) {
            cur.input = cur.input.saturating_sub(o.input);
            cur.output = cur.output.saturating_sub(o.output);
            cur.cache_5m_write = cur.cache_5m_write.saturating_sub(o.cache_5m_write);
            cur.cache_1h_write = cur.cache_1h_write.saturating_sub(o.cache_1h_write);
            cur.cache_read = cur.cache_read.saturating_sub(o.cache_read);
            cur.total = cur.input + cur.output + cur.cache_5m_write + cur.cache_1h_write + cur.cache_read;
            if cur.total == 0 {
                base.remove(k);
            }
        }
    }
}

fn subtract_workload(base: &mut BTreeMap<String, WorkloadCost>, other: &BTreeMap<String, WorkloadCost>) {
    for (k, o) in other {
        if let Some(cur) = base.get_mut(k) {
            cur.tokens = cur.tokens.saturating_sub(o.tokens);
            cur.cost_usd = (cur.cost_usd - o.cost_usd).max(0.0);
            if cur.tokens == 0 && cur.cost_usd == 0.0 {
                base.remove(k);
            }
        }
    }
}

#[cfg(test)]
mod tests;
