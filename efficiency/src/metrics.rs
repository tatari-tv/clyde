//! Pure, deterministic math over a session's signals: token/cost aggregation, the cache-efficiency
//! ratios, and (Phase 3) the behavioral counters and turn-duration percentiles (design "Signals
//! (full scope)" / "Data Model", `docs/design/2026-07-22-session-efficiency-signals.md`).
//!
//! This module owns the two scope-level types the whole crate folds over -- [`RawCounters`]
//! (additive, summable across scopes) and [`EfficiencySignals`] (counters + the metrics DERIVED
//! from them for that scope). The Aggregation invariant lives here: [`RawCounters::merge`] unions
//! additive counters and the duration sample, and [`finalize`] recomputes every derived metric
//! (ratios, percentiles) from the unioned counters -- never by averaging or field-summing sub-scope
//! derived values. `extract`/`fold` populate and union these; `metrics` never touches the
//! filesystem.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use claude_pricing::{AssistantEntry, Pricing, TokenUsage};
use common::metrics::TokenTotals;
use common::time::TimestampExt;
use jiff::civil::Date;
use log::{debug, warn};
use serde::{Deserialize, Serialize};

/// Tokens + `$` attributed to one workflow bucket (a skill or an MCP tool). Additive across the
/// records that carry the same attribution key, and across scopes in [`RawCounters::merge`].
///
/// `Serialize`/`Deserialize` (kebab-case) is added in Phase 6: the whole nested [`SessionEfficiency`]
/// serializes to the catalog's `efficiency_json` TEXT column and re-parses out of it. The wire shape
/// is deliberately kebab-case to match the house convention and the export contract.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct WorkloadCost {
    pub tokens: u64,
    pub cost_usd: f64,
}

impl WorkloadCost {
    fn merge(&mut self, other: &WorkloadCost) {
        self.tokens += other.tokens;
        self.cost_usd += other.cost_usd;
    }
}

/// Invocations of one MCP tool and their call-to-result time. Every field is a count or a sum, so it
/// adds across scopes and subtracts exactly (no max, no percentile).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct McpCalls {
    pub calls: u64,
    /// Calls with a paired, timestamped result; the denominator for Avg.
    pub timed: u64,
    pub total_ms: u64,
}

impl McpCalls {
    fn merge(&mut self, other: &McpCalls) {
        self.calls += other.calls;
        self.timed += other.timed;
        self.total_ms += other.total_ms;
    }
}

/// Which mechanism triggered a context compaction. `auto` = Claude Code ran the context to the wall
/// and compacted on its own (a signal the session was oversized); `manual` = the user invoked it.
/// A typed vocabulary, not free strings (house typed-values rule); an unrecognized `trigger` string
/// is warn-and-skipped by the extractor rather than coerced into either variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompactionTrigger {
    Auto,
    Manual,
}

impl CompactionTrigger {
    /// Parse the `compactMetadata.trigger` string. Handles BOTH live values (`auto`, and the
    /// `manual` shape the Phase 0 fixtures synthesize since it never occurred in the sampled
    /// corpus). Any other value yields `None` -> the extractor skips that compaction, never
    /// fabricating a trigger.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::Auto),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// One `compact_boundary` event: the trigger, the tokens before/after the compaction, and the dead
/// wall-clock it cost. `pre_tokens - post_tokens` is the reclaimed context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Compaction {
    pub trigger: CompactionTrigger,
    pub pre_tokens: u64,
    pub post_tokens: u64,
    pub duration_ms: u64,
}

/// Raw additive counters for one scope (a parent transcript, a subagent, or the whole-session
/// aggregate). Everything here is summable across scopes by [`merge`](RawCounters::merge): scalar
/// counters add, the `turn_durations_ms` SAMPLE and the `compactions` list concatenate, and the
/// attribution maps merge key-wise. The derived metrics ([`EfficiencySignals`]) are NEVER stored
/// here -- they are recomputed from these counters by [`finalize`], so nothing can diverge.
///
/// `Default` is written by hand: a fresh accumulator is "counted" (`skill_calls` / `mcp_calls` are
/// `Some(empty)`), while a blob parsed from before call counting existed reads `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct RawCounters {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_5m_write_tokens: u64,
    pub cache_1h_write_tokens: u64,
    pub cost_usd: f64,
    /// Count of assistant turns (billable assistant records), per Phase 2. Distinct from
    /// `turn_durations_ms.len()`, which counts `turn_duration` system records.
    pub turns: u64,
    /// The turn-duration SAMPLE (ms), not percentiles -- percentiles do not sum, so the aggregate
    /// recomputes them from the UNIONED sample (Aggregation invariant).
    pub turn_durations_ms: Vec<u64>,
    pub compactions: Vec<Compaction>,
    /// Count of ALL `tool_result` blocks (errored or not) -- one per completed tool call. The
    /// denominator for `tool_error_rate`; `tool_errors` is a subset of this, so `tool_errors <=
    /// tool_calls` always holds.
    pub tool_calls: u64,
    /// `tool_result` blocks with `is_error == true` (the only sound tool-failure predicate).
    pub tool_errors: u64,
    /// Subset of `tool_errors` whose top-level `toolUseResult` matches the `Error: Exit code N`
    /// Bash-failure shape. ALWAYS `<= tool_errors` (a strict subset, never an independent count).
    pub bash_command_failures: u64,
    /// `toolUseResult.interrupted == true` (structured interrupt).
    pub interrupts_structured: u64,
    /// `[Request interrupted by user]` / `... for tool use` user-text markers.
    pub interrupts_text: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
    pub effort_high: u64,
    pub effort_xhigh: u64,
    /// `message.model` distribution (count of assistant records per model id).
    pub model_mix: BTreeMap<String, u64>,
    /// Per-model TOKEN breakdown (Phase 2, `report-collect-once-render-from-data`). Distinct from
    /// `model_mix` (a record COUNT per model): this is the input/output/cache token split per model,
    /// the missing signal report's "Totals by model" table needs and could not reconstruct from the
    /// catalog before. Additive across scopes like every other raw counter -- unioned key-wise in
    /// [`merge`](Self::merge), never a field-sum of a derived value (Aggregation invariant). Carries
    /// NO `$` field: per-model cost is priced LAST from these unioned totals via
    /// `common::metrics::price`, so a priced dollar can never be summed by accident.
    pub by_model: BTreeMap<String, TokenTotals>,
    /// The same per-model token split as [`Self::by_model`], bucketed by the UTC day each turn
    /// happened (`day -> model -> TokenTotals`). Summed over days it equals `by_model` model for
    /// model, which is what lets a report put a multi-day session's spend on the days it was spent
    /// instead of on the day it began. A turn with no timestamp lands on the session's begin day
    /// (`fold` places it), never dropped.
    ///
    /// `#[serde(default)]`, and deliberately ALWAYS serialized, even empty: a blob written before this
    /// field existed has no `by-day` key at all, and the catalog's backfill predicate reads exactly
    /// that absence (`json_extract(efficiency_json, '$.aggregate.raw."by-day"') IS NULL`) to find the
    /// rows a reindex should bucket. An empty map on a session with tokens would read as "bucketed".
    #[serde(default)]
    pub by_day: BTreeMap<Date, BTreeMap<String, TokenTotals>>,
    /// Tokens/`$` grouped by `attributionSkill`.
    pub by_skill: BTreeMap<String, WorkloadCost>,
    /// Tokens/`$` grouped by `attributionMcpTool`.
    pub by_mcp_tool: BTreeMap<String, WorkloadCost>,
    /// Models this scope's turns named that the EMBEDDED feed could not price, so their tokens
    /// contributed $0 to `cost_usd`. Populated only for turns carrying non-zero tokens: a zero-token
    /// unpriced model (`<synthetic>`) costs $0 correctly and is dropped here exactly as
    /// `report::has_tokens` drops it, so the two paths agree on what counts as a real gap.
    ///
    /// `#[serde(default)]` so an `efficiency_json` blob written before this field existed
    /// deserializes to an empty set. That is why this phase takes NO `SCHEMA_VERSION` bump: the set
    /// would be empty on every existing row anyway (see the design's Resolved Decisions).
    ///
    /// Deliberately NOT unioned into report's `untracked_models`: this set is computed against the
    /// embedded feed at reindex time, while report prices against a FETCHED feed at read time
    /// (`common/src/metrics.rs` documents that split), so a model unpriced here and priced by the
    /// live feed would be named untracked in an artifact that priced it correctly.
    #[serde(default)]
    pub unpriced_models: BTreeSet<String>,
    /// Invocations per skill, from `Skill` tool_use blocks and slash commands. `None` only when parsed
    /// from a blob written before call counting existed.
    ///
    /// Field-level `#[serde(default)]` gives `Option::default()`, so an absent key parses to `None`,
    /// while the hand-written [`Default`] starts every accumulator at `Some(empty)`. Deliberately no
    /// `skip_serializing_if`: a recomputed blob always carries the key, even as `{}`, which is what
    /// the catalog's v16 predicate reads.
    #[serde(default)]
    pub skill_calls: Option<BTreeMap<String, u64>>,
    /// Invocations and call-to-result time per MCP tool, keyed `server__tool` (the tool_use name's
    /// already-normalized server segment). `None` exactly as for [`Self::skill_calls`].
    #[serde(default)]
    pub mcp_calls: Option<BTreeMap<String, McpCalls>>,
}

impl Default for RawCounters {
    fn default() -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_5m_write_tokens: 0,
            cache_1h_write_tokens: 0,
            cost_usd: 0.0,
            turns: 0,
            turn_durations_ms: Vec::new(),
            compactions: Vec::new(),
            tool_calls: 0,
            tool_errors: 0,
            bash_command_failures: 0,
            interrupts_structured: 0,
            interrupts_text: 0,
            web_search_requests: 0,
            web_fetch_requests: 0,
            effort_high: 0,
            effort_xhigh: 0,
            model_mix: BTreeMap::new(),
            by_model: BTreeMap::new(),
            by_day: BTreeMap::new(),
            by_skill: BTreeMap::new(),
            by_mcp_tool: BTreeMap::new(),
            unpriced_models: BTreeSet::new(),
            skill_calls: Some(BTreeMap::new()),
            mcp_calls: Some(BTreeMap::new()),
        }
    }
}

/// The pricing source efficiency's catalog reindex path prices against -- ALWAYS
/// `Pricing::embedded()`, never a live/fetched feed (`Pricing::auto`). This is the Phase 1
/// pricing-source seam decision (`docs/design/2026-07-24-report-collect-once-render-from-data.md`):
/// a catalog value (`cost_usd` in a persisted `efficiency_json`) must be deterministic and
/// reproducible from the same JSONL on a later reindex regardless of network state or feed
/// staleness at that time. `report`, by contrast, prices via a fetched `Pricing` (`lib.rs:139`) so
/// a report reflects the current feed. Cached once (`Pricing::embedded()` clones its tables on
/// every call) since this is on the per-record hot path (`add_usage`).
fn embedded_pricing() -> &'static Pricing {
    static PRICING: OnceLock<Pricing> = OnceLock::new();
    PRICING.get_or_init(Pricing::embedded)
}

/// Does this turn carry any tokens at all? The same predicate as `report::has_tokens` (which reads
/// `TokenTotals::total`, itself the sum of these five fields), stated over the pre-aggregation
/// `TokenUsage` shape because [`RawCounters::add_usage`] decides per turn, before anything is folded.
/// The two definitions must agree: that agreement is what makes `unpriced-models` and report's
/// `untracked_models` count the same thing as a real pricing gap.
fn usage_has_tokens(usage: &TokenUsage) -> bool {
    usage.input_tokens
        + usage.output_tokens
        + usage.cache_read_tokens
        + usage.cache_5m_write_tokens
        + usage.cache_1h_write_tokens
        != 0
}

impl RawCounters {
    /// Sum of every token field (mirrors `report::session::TokenTotals::total`).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            + self.output_tokens
            + self.cache_read_tokens
            + self.cache_5m_write_tokens
            + self.cache_1h_write_tokens
    }

    /// Fold one assistant turn's usage into these counters, returning the `$` this turn cost so the
    /// caller can attribute it (to a skill/MCP bucket) without recomputing. `cost_usd` uses the
    /// existing `claude_pricing::calculate_usd` (no new cost math, per the design's Non-Goals); an
    /// unpriced model contributes 0 to `cost_usd` and is logged once per occurrence, matching the
    /// house skip-and-warn pattern in `cost::lib`/`report::report`.
    pub fn add_usage(&mut self, model: &str, usage: &TokenUsage) -> f64 {
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.cache_read_tokens += usage.cache_read_tokens;
        self.cache_5m_write_tokens += usage.cache_5m_write_tokens;
        self.cache_1h_write_tokens += usage.cache_1h_write_tokens;
        self.turns += 1;
        *self.model_mix.entry(model.to_string()).or_default() += 1;
        // Per-model token split (Phase 2): fold this turn's usage into the model's `TokenTotals`
        // via the SAME `common::metrics::TokenTotals::add` report uses, so the per-model breakdown
        // is byte-identical to report's JSONL-derived one and the two can never drift.
        self.by_model.entry(model.to_string()).or_default().add(usage);
        // Shared with `report` via `common::metrics::price` (Phase 1); `pricing` here is always
        // `embedded_pricing()`, never a fetched feed -- see that function's doc for why.
        // An unpriced model is DISCLOSED, not just logged. The bare `unwrap_or_else(|| 0.0)` this
        // replaces laundered the failure into a $0 that reads as a real price on every surface that
        // consumes the blob's `cost-usd` (`clyde efficiency session`, `--narrate`, MCP
        // `session_efficiency`) and into the indexed-but-unread `cost_usd` column any future ranking
        // feature would trust. `cost::oracle` is the in-house precedent for matching this call rather
        // than `.ok()`-ing it.
        //
        // The insert is gated on the turn carrying tokens, mirroring `report::has_tokens`: a
        // zero-token unpriced model (`<synthetic>`, measured at 72 rows all-zero) contributes $0
        // CORRECTLY and is not a gap. Recording it would make the set noise on every host and hide
        // the one case it exists to surface.
        let cost = match common::metrics::price(model, usage, embedded_pricing()) {
            Some(cost) => cost,
            None => {
                warn!("metrics::add_usage: unpriced model `{model}`, contributing $0 to cost_usd");
                if usage_has_tokens(usage) {
                    self.unpriced_models.insert(model.to_string());
                }
                0.0
            }
        };
        self.cost_usd += cost;
        cost
    }

    /// Put one turn's usage in its day's bucket ([`Self::by_day`]). Separate from
    /// [`add_usage`](Self::add_usage) because the day is not always known when the turn is read: a
    /// record with no timestamp is held back and bucketed on the session's begin day by `fold`.
    pub fn bucket_usage(&mut self, day: Date, model: &str, usage: &TokenUsage) {
        self.by_day
            .entry(day)
            .or_default()
            .entry(model.to_string())
            .or_default()
            .add(usage);
    }

    /// Fold a whole per-model split into one day's bucket. The undated-turn path: `fold` carries the
    /// held-back tokens here once it knows the session's begin day.
    pub fn bucket_totals(&mut self, day: Date, by_model: &BTreeMap<String, TokenTotals>) {
        let bucket = self.by_day.entry(day).or_default();
        for (model, totals) in by_model {
            bucket.entry(model.clone()).or_default().merge(totals);
        }
    }

    /// Count `n` invocations of `skill`. Counting makes the scope "counted" if it was not.
    pub fn add_skill_calls(&mut self, skill: &str, n: u64) {
        *self
            .skill_calls
            .get_or_insert_with(BTreeMap::new)
            .entry(skill.to_string())
            .or_default() += n;
    }

    /// The MCP tool's call entry, creating it (and making the scope "counted") on first use.
    pub fn mcp_call_mut(&mut self, key: &str) -> &mut McpCalls {
        self.mcp_calls
            .get_or_insert_with(BTreeMap::new)
            .entry(key.to_string())
            .or_default()
    }

    /// Phase 2 seam: fold a parsed `claude_pricing::AssistantEntry` (as returned by
    /// `parse_jsonl_file`) into these counters. Delegates to [`add_usage`](Self::add_usage) so token
    /// and cost accumulation has exactly ONE code path shared with Phase 3's per-record extractor,
    /// and buckets it on its own timestamp's UTC day.
    pub fn add_entry(&mut self, entry: &AssistantEntry) {
        let _ = self.add_usage(&entry.model, &entry.usage);
        self.bucket_usage(entry.timestamp.utc_date(), &entry.model, &entry.usage);
    }

    /// Union `other` into `self` (the Aggregation invariant's additive step): scalar counters add,
    /// the duration sample and the compaction list concatenate, and the attribution/model maps
    /// merge key-wise. Derived metrics are NOT merged here -- the caller recomputes them from the
    /// unioned counters via [`finalize`].
    pub fn merge(&mut self, other: &RawCounters) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_5m_write_tokens += other.cache_5m_write_tokens;
        self.cache_1h_write_tokens += other.cache_1h_write_tokens;
        self.cost_usd += other.cost_usd;
        self.turns += other.turns;
        self.turn_durations_ms.extend_from_slice(&other.turn_durations_ms);
        self.compactions.extend_from_slice(&other.compactions);
        self.tool_calls += other.tool_calls;
        self.tool_errors += other.tool_errors;
        self.bash_command_failures += other.bash_command_failures;
        self.interrupts_structured += other.interrupts_structured;
        self.interrupts_text += other.interrupts_text;
        self.web_search_requests += other.web_search_requests;
        self.web_fetch_requests += other.web_fetch_requests;
        self.effort_high += other.effort_high;
        self.effort_xhigh += other.effort_xhigh;
        for (model, count) in &other.model_mix {
            *self.model_mix.entry(model.clone()).or_default() += count;
        }
        for (model, totals) in &other.by_model {
            self.by_model.entry(model.clone()).or_default().merge(totals);
        }
        for (day, by_model) in &other.by_day {
            self.bucket_totals(*day, by_model);
        }
        for (skill, wc) in &other.by_skill {
            self.by_skill.entry(skill.clone()).or_default().merge(wc);
        }
        for (tool, wc) in &other.by_mcp_tool {
            self.by_mcp_tool.entry(tool.clone()).or_default().merge(wc);
        }
        // A set union, which is the additive operation for a set: the aggregate discloses every model
        // ANY scope failed to price, so a gap in a subagent cannot vanish from the whole-session view.
        self.unpriced_models.extend(other.unpriced_models.iter().cloned());
        // An uncounted side (`None`, an old blob) makes the union uncounted: a partial count must not
        // pass for a whole one.
        self.skill_calls = match (self.skill_calls.take(), &other.skill_calls) {
            (Some(mut mine), Some(theirs)) => {
                for (skill, n) in theirs {
                    *mine.entry(skill.clone()).or_default() += n;
                }
                Some(mine)
            }
            _ => None,
        };
        self.mcp_calls = match (self.mcp_calls.take(), &other.mcp_calls) {
            (Some(mut mine), Some(theirs)) => {
                for (key, calls) in theirs {
                    mine.entry(key.clone()).or_default().merge(calls);
                }
                Some(mine)
            }
            _ => None,
        };
    }
}

/// Counters + the derived metrics computed FOR THAT SCOPE from its own counters (design "Data
/// Model"). Every field here is a pure function of [`RawCounters`]; [`finalize`] is the single
/// place that computes them, so a scope's derived values can never drift from its raw counters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct EfficiencySignals {
    pub raw: RawCounters,
    pub cache_read_share: Option<f64>,
    pub cache_1h_write_fraction: Option<f64>,
    pub tokens_per_turn: Option<f64>,
    pub cost_per_turn_usd: Option<f64>,
    /// `tool_errors / tool_calls`. `None` when the scope made no tool calls (denominator 0) -- no
    /// rate to speak of, rendered `n/a`, never `NaN`. A ratio of sums at the aggregate (recomputed
    /// from unioned counters), never an average of per-scope rates.
    pub tool_error_rate: Option<f64>,
    pub turn_ms_p50: Option<u64>,
    pub turn_ms_p90: Option<u64>,
    pub turn_ms_max: Option<u64>,
}

/// Compute every derived metric for a scope from its `RawCounters`. This is the ONE recompute path:
/// per-scope finalization and the aggregate finalization both call it, so the aggregate is exactly
/// `finalize(union of all scopes' counters)` and nothing is a stored redundant field (Aggregation
/// invariant). An all-zero scope yields every derived field `None` (never `NaN`).
pub fn finalize(raw: RawCounters) -> EfficiencySignals {
    let (turn_ms_p50, turn_ms_p90, turn_ms_max) = turn_duration_percentiles(&raw.turn_durations_ms);
    let signals = EfficiencySignals {
        cache_read_share: cache_read_share(&raw),
        cache_1h_write_fraction: cache_1h_write_fraction(&raw),
        tokens_per_turn: tokens_per_turn(&raw),
        cost_per_turn_usd: cost_per_turn_usd(&raw),
        tool_error_rate: tool_error_rate(&raw),
        turn_ms_p50,
        turn_ms_p90,
        turn_ms_max,
        raw,
    };
    debug!(
        "finalize: turns={} total-tokens={} cost-usd={} cache-read-share={:?} tool-calls={} \
         tool-errors={} tool-error-rate={:?} bash-failures={} compactions={} durations={} \
         p50={:?} p90={:?} max={:?}",
        signals.raw.turns,
        signals.raw.total_tokens(),
        signals.raw.cost_usd,
        signals.cache_read_share,
        signals.raw.tool_calls,
        signals.raw.tool_errors,
        signals.tool_error_rate,
        signals.raw.bash_command_failures,
        signals.raw.compactions.len(),
        signals.raw.turn_durations_ms.len(),
        signals.turn_ms_p50,
        signals.turn_ms_p90,
        signals.turn_ms_max,
    );
    signals
}

/// Sum `entries` (one scope's `AssistantEntry`s from `claude_pricing::parse_jsonl_file`) into
/// `RawCounters`, then [`finalize`] the derived metrics. Phase 2's token-only aggregation seam:
/// the behavioral counters stay at their `Default` (zero) since `AssistantEntry` carries none of
/// them, so `turn_ms_*`/`tool_errors`/etc. are all `None`/0 here. Phase 3's [`crate::extract`]
/// populates the full counter set from its own per-record parse.
pub fn aggregate_tokens(entries: &[AssistantEntry]) -> EfficiencySignals {
    debug!("aggregate_tokens: entries={}", entries.len());
    let mut raw = RawCounters::default();
    for entry in entries {
        raw.add_entry(entry);
    }
    finalize(raw)
}

/// `cache_read / (input + cache_read + cache_5m_write + cache_1h_write)` -- the SAME formula and
/// name as `report::aggregate`'s cache stats, via the shared `common::cache_read_share` helper
/// (design: "siblings behave identically", one definition, no drift). `None` only when the
/// denominator is 0 (a scope with zero assistant tokens); a scope with cache writes but zero reads
/// evaluates to `Some(0.0)` (real waste), never `None`.
pub fn cache_read_share(raw: &RawCounters) -> Option<f64> {
    common::cache_read_share(
        raw.input_tokens,
        raw.cache_read_tokens,
        raw.cache_5m_write_tokens,
        raw.cache_1h_write_tokens,
    )
}

/// `cache_1h_write / (cache_5m_write + cache_1h_write)`. `None` when the scope wrote no cache at
/// all (denominator 0) -- there's no write mix to have a fraction of.
pub fn cache_1h_write_fraction(raw: &RawCounters) -> Option<f64> {
    let denom = raw.cache_5m_write_tokens + raw.cache_1h_write_tokens;
    if denom == 0 {
        None
    } else {
        Some(raw.cache_1h_write_tokens as f64 / denom as f64)
    }
}

fn tokens_per_turn(raw: &RawCounters) -> Option<f64> {
    if raw.turns == 0 {
        None
    } else {
        Some(raw.total_tokens() as f64 / raw.turns as f64)
    }
}

fn cost_per_turn_usd(raw: &RawCounters) -> Option<f64> {
    if raw.turns == 0 { None } else { Some(raw.cost_usd / raw.turns as f64) }
}

/// `tool_errors / tool_calls` -- the tool-error rate the design's Phase 4 scoring checks against
/// `tool-error-rate-ceiling`. `None` when the scope made no tool calls (denominator 0). Because
/// `tool_errors <= tool_calls` structurally, the rate is always in `[0, 1]`.
fn tool_error_rate(raw: &RawCounters) -> Option<f64> {
    if raw.tool_calls == 0 {
        None
    } else {
        Some(raw.tool_errors as f64 / raw.tool_calls as f64)
    }
}

/// p50/p90/max of a turn-duration sample (ms), using the nearest-rank method (`ceil(p * n)`-th
/// value, 1-indexed). Recomputed from the UNIONED sample at the aggregate (percentiles do not sum).
/// An empty sample yields `(None, None, None)`.
fn turn_duration_percentiles(sample: &[u64]) -> (Option<u64>, Option<u64>, Option<u64>) {
    if sample.is_empty() {
        return (None, None, None);
    }
    let mut sorted = sample.to_vec();
    sorted.sort_unstable();
    let p50 = nearest_rank(&sorted, 0.50);
    let p90 = nearest_rank(&sorted, 0.90);
    let max = sorted.last().copied();
    (p50, p90, max)
}

/// Nearest-rank percentile of an already-sorted, non-empty slice: the `ceil(p * n)`-th value
/// (1-indexed), clamped to the last index. `p` is in `[0, 1]`.
fn nearest_rank(sorted: &[u64], p: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let rank = (p * n as f64).ceil() as usize;
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted.get(idx).copied()
}

#[cfg(test)]
mod tests;
