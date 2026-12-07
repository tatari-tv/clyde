//! The top-level `clyde.yml` config loader.
//!
//! This is the FIRST file-backed config clyde reads (nothing read `clyde.yml` before). It is
//! intentionally minimal: one field today (`date-tz`), strict schema (`deny_unknown_fields`), and
//! a missing file is NOT an error -- it yields defaults. The CLI layer loads this once and threads
//! the resolved [`DateTz`](crate::DateTz) into [`parse_since`](crate::parse_since), keeping the
//! parser pure.

use std::path::{Path, PathBuf};

use eyre::{Context, Result};
use serde::Deserialize;

use crate::repo::ptn::ReposlugPtn;
use crate::since::DateTz;

/// Project name, used to resolve `~/.config/<project>/<project>.yml`.
const PROJECT: &str = "clyde";

/// The serde view of `date-tz: utc | local`. Kept separate from [`DateTz`] (which is a pure
/// parser input with no serde derives) so the config schema and the parser type stay decoupled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum DateTzConfig {
    #[default]
    Utc,
    Local,
}

impl From<DateTzConfig> for DateTz {
    fn from(value: DateTzConfig) -> Self {
        match value {
            DateTzConfig::Utc => DateTz::Utc,
            DateTzConfig::Local => DateTz::Local,
        }
    }
}

/// The serde view of `render.format`: the default output format for `report render` when
/// `--format` is omitted. Mirrors the `report` crate's `cli::Format` variants (kebab-case), but
/// lives here because `common` cannot depend on `report`; the mapping to `cli::Format` is done in
/// `report`. Defaults to `markdown`, matching the built-in default, so an absent config is a no-op.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FormatConfig {
    #[default]
    Markdown,
    Pdf,
    MarqueeMarkdown,
    Html,
    MarqueeHtml,
}

/// Default model pin for every LLM job `report` runs (`render.model`).
///
/// ONE pin covers both jobs -- the prose slots and the eval judge -- because both default to
/// `claude-opus-4-8` (Scott, 2026-07-24: "just use claude opus 4-8"), which is the model the keyless
/// spike verified on both. Named `model`, not `markdown-model`: the key was originally named for
/// `Kind::Markdown`, the whole-document authoring job that design "Render Inversion" deleted, and a
/// key named after a job that no longer exists is the cognitive-dissonance case the house rules
/// forbid. This is the ONE home for the default: the `report` crate reads it from here rather than
/// carrying its own copy, so the two cannot drift.
pub const DEFAULT_MODEL: &str = "claude-opus-4-8";
/// Default output ceiling for the eval judge (`render.judge-max-output-tokens`).
///
/// 32,000, inherited unchanged from the deleted whole-document markdown job it was sized for (twice
/// the largest markdown output ever measured: 16,117 tokens on the 1,310-session 2026-07 month), and
/// half of what the `claude` CLI grants `claude-opus-4-8` (64,000).
///
/// This is now GENEROUS to the point of being nominal: the judge emits a four-object JSON verdict,
/// nowhere near 32,000 tokens. It is left at the inherited value deliberately -- retiring the
/// misleading NAME is this change's scope, and re-deriving the number is a separate decision with
/// its own measurement. The ceiling still bites if a judge ever runs away, which is all it is for.
pub const DEFAULT_JUDGE_MAX_OUTPUT_TOKENS: u32 = 32_000;

/// Default output ceiling for a prose SLOT (`render.slot-max-output-tokens`).
///
/// 1,500: a slot is three to six sentences of digit-free prose with `{{fact:key}}` placeholders
/// where the figures go. The Phase 0 verification of the `executive-summary` slot returned 217
/// output tokens, so this is nearly 7x the measured shape while staying small enough that a model
/// that starts writing a whole document hits the ceiling instead of billing for one. Deliberately
/// orders of magnitude below the whole-document ceilings above: that gap IS the cost argument for
/// the inversion.
pub const DEFAULT_SLOT_MAX_OUTPUT_TOKENS: u32 = 1_500;

/// Default row count a long HTML table shows before folding the rest into a `<details>` expander
/// (`render.table-top-n`).
pub const DEFAULT_TABLE_TOP_N: usize = 10;

fn default_table_top_n() -> usize {
    DEFAULT_TABLE_TOP_N
}

/// Deserialize `render.table-top-n`, rejecting `0` loudly and by name: a top-0 table shows no rows
/// at all and hides the whole table behind its expander.
fn de_table_top_n<'de, D>(deserializer: D) -> std::result::Result<usize, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = usize::deserialize(deserializer)?;
    if value == 0 {
        return Err(serde::de::Error::custom(
            "render.table-top-n must be greater than 0; a top-0 table shows no rows",
        ));
    }
    Ok(value)
}

/// Default `render.waste.heavy-models`: model-name substrings that count as heavy.
pub const DEFAULT_HEAVY_MODELS: [&str; 2] = ["opus", "fable"];

/// Default `render.waste.short-session-turns`: a session with at most this many turns is short.
pub const DEFAULT_SHORT_SESSION_TURNS: u64 = 3;

fn default_heavy_models() -> Vec<String> {
    DEFAULT_HEAVY_MODELS.iter().map(|m| (*m).to_string()).collect()
}

fn default_short_session_turns() -> u64 {
    DEFAULT_SHORT_SESSION_TURNS
}

/// Deserialize `render.waste.heavy-models`, rejecting a blank entry loudly and by name: a blank
/// substring matches every model, which would flag every short session as heavy.
fn de_heavy_models<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let models = Vec::<String>::deserialize(deserializer)?;
    if models.iter().any(|m| m.trim().is_empty()) {
        return Err(serde::de::Error::custom(
            "render.waste.heavy-models entries must not be blank; a blank substring matches every model",
        ));
    }
    Ok(models)
}

/// The `render.waste:` section: where the "heavy model on a short session" line sits. Both keys
/// default, so an absent section is all-defaults.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub struct WasteConfig {
    /// Model-name substrings (case-insensitive) that count as a heavy model.
    #[serde(default = "default_heavy_models", deserialize_with = "de_heavy_models")]
    heavy_models: Vec<String>,
    /// A session with at most this many turns is short.
    #[serde(default = "default_short_session_turns")]
    short_session_turns: u64,
}

impl Default for WasteConfig {
    fn default() -> Self {
        Self {
            heavy_models: default_heavy_models(),
            short_session_turns: default_short_session_turns(),
        }
    }
}

fn default_model() -> String {
    DEFAULT_MODEL.to_string()
}

fn default_judge_max_output_tokens() -> u32 {
    DEFAULT_JUDGE_MAX_OUTPUT_TOKENS
}

fn default_slot_max_output_tokens() -> u32 {
    DEFAULT_SLOT_MAX_OUTPUT_TOKENS
}

/// Deserialize `render.judge-max-output-tokens`, rejecting `0` loudly and BY NAME.
///
/// There are TWO of these rather than one shared `de_nonzero` for a mechanical reason: serde_yaml
/// renders a [`serde::de::Error::custom`] with the enclosing SECTION and the source location but
/// never the field name (`render: <msg> at line 2 column 3`), so a shared validator naming no key
/// would leave the reader guessing which of the two ceilings they broke. The key is therefore
/// hardcoded per call. The shared body still lives in one place ([`nonzero_ceiling`]).
fn de_judge_max_output_tokens<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    nonzero_ceiling(deserializer, "render.judge-max-output-tokens")
}

/// Deserialize `render.slot-max-output-tokens`. See [`de_judge_max_output_tokens`] for why the
/// two keys get one function each.
fn de_slot_max_output_tokens<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    nonzero_ceiling(deserializer, "render.slot-max-output-tokens")
}

/// Reject a zero output ceiling, naming the key the caller passed.
///
/// `0` is the one value that is never a legitimate budget: it fails every render. The hand-written
/// [`RenderConfig::default`] only protects the ABSENT case, so an explicit `...-max-output-tokens: 0`
/// needs this.
///
/// No UPPER bound is enforced, deliberately. Both transports already fail loudly on a ceiling the
/// model cannot honor -- the api path returns a 400, and the cli path is cut at the granted ceiling and
/// bails on `stop_reason: max_tokens` before the after-the-fact budget check is ever reached -- and
/// bounding it here would require a per-model capability table, i.e. fast-changing data baked into
/// slow-changing logic.
fn nonzero_ceiling<'de, D>(deserializer: D, key: &str) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u32::deserialize(deserializer)?;
    if value == 0 {
        return Err(serde::de::Error::custom(format!(
            "{key} must be greater than 0; a ceiling of 0 fails every render"
        )));
    }
    Ok(value)
}

/// The `render:` section of `clyde.yml`: defaults for `report render`. Every field defaults, so an
/// absent section is all-defaults.
///
/// `Default` is HAND-WRITTEN (not derived): the two model pins have meaningful non-empty defaults,
/// and a derived `Default` would substitute `String::new()` -- an empty `--model` argument, which is
/// not a valid model and would fail at the transport instead of resolving to the documented pin.
/// Hand-writing keeps `RenderConfig::default()` and a from-scratch deserialize in lock step.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub struct RenderConfig {
    /// Default output format when `--format` is omitted on the command line. Defaults to markdown.
    #[serde(default)]
    format: FormatConfig,
    /// Model pin for both LLM jobs, the prose slots and the eval judge. Defaults to
    /// [`DEFAULT_MODEL`].
    #[serde(default = "default_model")]
    model: String,
    /// Output ceiling for the eval judge. Defaults to
    /// [`DEFAULT_JUDGE_MAX_OUTPUT_TOKENS`]. `0` is rejected loudly.
    #[serde(
        default = "default_judge_max_output_tokens",
        deserialize_with = "de_judge_max_output_tokens"
    )]
    judge_max_output_tokens: u32,
    /// Output ceiling for one prose slot. Defaults to [`DEFAULT_SLOT_MAX_OUTPUT_TOKENS`]. `0` is
    /// rejected loudly.
    #[serde(
        default = "default_slot_max_output_tokens",
        deserialize_with = "de_slot_max_output_tokens"
    )]
    slot_max_output_tokens: u32,
    /// Rows a long HTML table shows before the rest fold into a `<details>` expander. Defaults to
    /// [`DEFAULT_TABLE_TOP_N`]. `0` is rejected loudly.
    #[serde(default = "default_table_top_n", deserialize_with = "de_table_top_n")]
    table_top_n: usize,
    /// The "heavy model on a short session" thresholds.
    #[serde(default)]
    waste: WasteConfig,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self {
            format: FormatConfig::default(),
            model: default_model(),
            judge_max_output_tokens: default_judge_max_output_tokens(),
            slot_max_output_tokens: default_slot_max_output_tokens(),
            table_top_n: default_table_top_n(),
            waste: WasteConfig::default(),
        }
    }
}

/// The `efficiency:` section of `clyde.yml`: the thresholds `clyde efficiency` scores a session's
/// aggregate signals against (design "Config", `docs/design/2026-07-22-session-efficiency-signals.md`).
///
/// These define the *what* (where the line sits), never the *whether* (that scoping is CLI-flag
/// scope, per the house config rule). Every field defaults, so an absent `efficiency:` section is
/// all-defaults. `Default` is HAND-WRITTEN (not derived): the numeric thresholds have meaningful
/// non-zero defaults, and a derived `Default` would silently substitute the type's zero value
/// (`0.0` floor / `0.0` ceiling / `false` flag / `0` gates) -- a floor of 0.0 flags nothing and a
/// ceiling of 0.0 flags everything, both of which diverge from what a missing file must resolve to.
/// Hand-writing keeps `EfficiencyConfig::default()` and a from-scratch deserialize in lock step.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub struct EfficiencyConfig {
    /// `cache-read-share` below this fraction flags the session as cache-wasteful -- but ONLY when
    /// the session is eligible (see the two gates below). Default `0.6`.
    #[serde(default = "default_cache_read_share_floor", deserialize_with = "de_fraction")]
    cache_read_share_floor: f64,
    /// `tool-error rate` (`tool_errors / tool_calls`) above this fraction flags the session as
    /// error-prone. Default `0.05`.
    #[serde(default = "default_tool_error_rate_ceiling", deserialize_with = "de_fraction")]
    tool_error_rate_ceiling: f64,
    /// When `true`, ANY auto-compaction in the session raises a flag (a session that ran the context
    /// to the wall). Independent of the eligibility gates. Default `true`.
    #[serde(default = "default_auto_compaction_flag")]
    auto_compaction_flag: bool,
    /// Eligibility gate: a session with fewer than this many total tokens cannot meaningfully reuse
    /// cache, so it is NOT scored for cache waste (prevents false positives on short one-shots).
    /// Default `20000`.
    #[serde(default = "default_minimum_total_tokens")]
    minimum_total_tokens: u64,
    /// Eligibility gate: a session with fewer than this many assistant turns is a quick one-shot
    /// where cache reads are structurally impossible, so it is NOT scored for cache waste. Default
    /// `3`.
    #[serde(default = "default_minimum_turns")]
    minimum_turns: u64,
}

impl Default for EfficiencyConfig {
    fn default() -> Self {
        Self {
            cache_read_share_floor: default_cache_read_share_floor(),
            tool_error_rate_ceiling: default_tool_error_rate_ceiling(),
            auto_compaction_flag: default_auto_compaction_flag(),
            minimum_total_tokens: default_minimum_total_tokens(),
            minimum_turns: default_minimum_turns(),
        }
    }
}

/// Deserialize a threshold that must be a finite fraction in `0.0..=1.0`. `cache-read-share-floor`
/// and `tool-error-rate-ceiling` are both compared against ratios that live in `[0, 1]`; a typo like
/// `1.1` (flag nothing) or `-0.1` (flag everything) or a non-finite `.nan`/`.inf` would silently
/// invert the scoring. Reject it loudly at parse time (fail closed) rather than quietly mis-scoring.
fn de_fraction<'de, D>(deserializer: D) -> std::result::Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f64::deserialize(deserializer)?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(serde::de::Error::custom(format!(
            "must be a finite fraction in 0.0..=1.0, got {value}"
        )));
    }
    Ok(value)
}

/// Serde default for `cache-read-share-floor`: below 60% cache reuse is the cache-waste line.
fn default_cache_read_share_floor() -> f64 {
    0.6
}

/// Serde default for `tool-error-rate-ceiling`: above 5% of tool calls erroring is the line.
fn default_tool_error_rate_ceiling() -> f64 {
    0.05
}

/// Serde default for `auto-compaction-flag`: on. Any auto-compaction is worth surfacing.
fn default_auto_compaction_flag() -> bool {
    true
}

/// Serde default for `minimum-total-tokens`: the cache-waste eligibility floor on token volume.
fn default_minimum_total_tokens() -> u64 {
    20000
}

/// Serde default for `minimum-turns`: the cache-waste eligibility floor on turn count.
fn default_minimum_turns() -> u64 {
    3
}

impl EfficiencyConfig {
    /// The `cache-read-share` floor: below it, an eligible session is flagged cache-wasteful.
    pub fn cache_read_share_floor(&self) -> f64 {
        self.cache_read_share_floor
    }

    /// The tool-error-rate ceiling: above it, a session is flagged error-prone.
    pub fn tool_error_rate_ceiling(&self) -> f64 {
        self.tool_error_rate_ceiling
    }

    /// Whether any auto-compaction raises a flag.
    pub fn auto_compaction_flag(&self) -> bool {
        self.auto_compaction_flag
    }

    /// The token-volume eligibility gate for cache-waste flagging.
    pub fn minimum_total_tokens(&self) -> u64 {
        self.minimum_total_tokens
    }

    /// The turn-count eligibility gate for cache-waste flagging.
    pub fn minimum_turns(&self) -> u64 {
        self.minimum_turns
    }
}

/// The parsed `clyde.yml`. Every field defaults, so an absent file deserializes to all-defaults.
///
/// `Default` is hand-written (NOT derived): `reindex_on_start` defaults to `true`, but a derived
/// `Default` would give the `bool` zero value `false` and diverge from the serde default a missing
/// file resolves to. Hand-writing keeps `Config::default()` and a from-scratch deserialize in lock
/// step.
///
/// `Eq` is deliberately NOT derived: the `efficiency:` section carries `f64` thresholds, which do
/// not implement `Eq`. `PartialEq` (what the tests' `assert_eq!` needs) is sufficient.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// How a bare `YYYY-MM-DD` date's midnight is interpreted by `--since`. Defaults to `utc`.
    #[serde(default)]
    date_tz: DateTzConfig,
    /// Defaults for `report render` (currently just the output format).
    #[serde(default)]
    render: RenderConfig,
    /// The Claude session transcript root `clyde mcp serve` reindexes and reads. Absent -> the
    /// platform default `~/.claude/projects`. A `clyde mcp serve` is spawned by an MCP host with
    /// fixed args (`mcp serve`, no flags reachable), so this config field is the only way to point
    /// it elsewhere; it replaces the old `session serve --projects-dir` flag.
    #[serde(default)]
    projects_dir: Option<PathBuf>,
    /// Whether `clyde mcp serve` runs a one-shot incremental reindex at startup (default `true`),
    /// so today's sessions are findable. Set `false` to serve a possibly-stale catalog and skip the
    /// startup scan (e.g. a very large catalog whose reindex would delay the MCP handshake). It
    /// replaces the old `session serve --no-reindex` flag.
    #[serde(default = "default_reindex_on_start")]
    reindex_on_start: bool,
    /// Off where long retention duplicates files.
    #[serde(default = "default_stage_on_reindex")]
    stage_on_reindex: bool,
    /// Thresholds `clyde efficiency` scores a session against. Absent -> all-defaults.
    #[serde(default)]
    efficiency: EfficiencyConfig,
    /// The REMOVED singular spelling, retained ONLY to produce a migration error. Deserializing it
    /// always fails, naming `repo-roots`.
    ///
    /// `deny_unknown_fields` already rejects an old `repo-root:` key, but its generic message names
    /// an unknown field without saying what replaced it, and a teammate reading it has no way to
    /// know the value simply became a list. The rename is NOT aliased: two keys meaning one value is
    /// what the house rules forbid, so this is one loud signal instead of two ways to spell one
    /// thing.
    #[serde(default, deserialize_with = "de_repo_root_renamed")]
    repo_root: RemovedKey,
    /// Where `<org>/<repo>` clones live, plural. Absent -> `[<home>/repos]`.
    ///
    /// Read by [`crate::repo`]'s rule 4 (the last-resort `<root>/<org>/<repo>[/...]` guess) and by
    /// `session::scope`'s cwd anchor. It is config rather than a wildcard on purpose: both match
    /// only under a declared root, so an arbitrary path cannot manufacture an org.
    ///
    /// A LIST because a teammate can run more than one (measured: Stephen runs both
    /// `~/code/work/<repo>` and `~/wt/<repo>`), and a single `PathBuf` silently costs the second one
    /// all attribution.
    ///
    /// Each entry is stored in BOTH its configured and its canonicalized spelling (deduped), because
    /// the matchers are lexical by design: a root reached through a symlink would otherwise never
    /// match a cwd recorded through the real path, and rule 4 would silently stop firing. See
    /// [`de_repo_roots`] for the validation, which also refuses an overlapping pair.
    #[serde(default = "default_repo_roots", deserialize_with = "de_repo_roots")]
    repo_roots: Vec<PathBuf>,
    /// Enrichment-coverage floor for `report collect`, as a fraction in `0.0..=1.0`. Absent -> `0.5`.
    ///
    /// The report's themes are supposed to cite each session's enrich `summary`, so a window where
    /// most sessions were never enriched produces a narrative resting on `ai-title` strings instead.
    /// Below this floor, collect WARNS on stderr and still writes the artifact: the gap is stated
    /// rather than hidden, and a low-coverage report is still worth having.
    #[serde(default = "default_min_enrichment", deserialize_with = "de_min_enrichment")]
    min_enrichment: f64,
    /// Hosts a git remote may confer WORK scope from. Absent -> `["github.com"]`.
    ///
    /// Config rather than a literal in the code, for two reasons the design measured. A shop with an
    /// internal GitHub Enterprise has to be able to say so without a code change; and the default is
    /// not a guess (all 59 `origin` remotes across `~/repos/tatari-tv/*` on desk.lan resolve to
    /// `github.com`, zero to anything else).
    ///
    /// An SSH `Host` alias is RESOLVED against this list rather than compared literally, so
    /// `git@github-work:tatari-tv/x` still confers work when the alias points at `github.com`. See
    /// [`crate::repo::host`].
    #[serde(default = "default_work_remote_hosts", deserialize_with = "de_work_remote_hosts")]
    work_remote_hosts: Vec<String>,
    /// Reposlug patterns naming which repos count as WORK: `<owner>/*` or `<owner>/<repo>`, a `!`
    /// prefix marking an exclude. Absent, or no `clyde.yml` at all -> [`DEFAULT_REPOSLUGS_PTNS`].
    ///
    /// A PRESENT key REPLACES the default outright, no merge: `[]` means zero repos are Work. This
    /// is the ONE source of work repos: the classifier reads it through `session::ScopePolicy`,
    /// built once beside [`Self::repo_roots`] (`docs/design/2026-09-27-reposlugs-ptns-from-config.md`).
    #[serde(default = "default_reposlugs_ptns", deserialize_with = "de_reposlugs_ptns")]
    reposlugs_ptns: Vec<ReposlugPtn>,
}

/// The one place `["tatari-tv/*"]` is spelled as a literal. Used by both [`default_reposlugs_ptns`]
/// (the serde default) and [`Config::default`] (missing-file case), so an absent key and an absent
/// file resolve to the exact same policy.
pub const DEFAULT_REPOSLUGS_PTNS: &[&str] = &["tatari-tv/*"];

/// The serde default for `reposlugs-ptns`: the built-in `tatari-tv/*` policy.
///
/// `expect` rather than propagating a `Result`: every entry in [`DEFAULT_REPOSLUGS_PTNS`] is a
/// compile-time literal already known to satisfy [`ReposlugPtn::parse`], so a failure here can only
/// mean the literal itself was edited into an invalid shape -- a programmer error to catch at
/// `cargo test` time, not a runtime condition any caller could recover from.
fn default_reposlugs_ptns() -> Vec<ReposlugPtn> {
    DEFAULT_REPOSLUGS_PTNS
        .iter()
        .map(|p| ReposlugPtn::parse(p).expect("DEFAULT_REPOSLUGS_PTNS entries must all parse"))
        .collect()
}

/// Deserialize `reposlugs-ptns`: each entry through [`ReposlugPtn::parse`], which already names
/// `reposlugs-ptns` and the offending entry in every rejection. `[]` is accepted (zero repos are
/// Work); see the field doc comment for why that is not the same as the key being absent.
fn de_reposlugs_ptns<'de, D>(deserializer: D) -> std::result::Result<Vec<ReposlugPtn>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let entries = Vec::<String>::deserialize(deserializer)?;
    entries
        .iter()
        .map(|raw| ReposlugPtn::parse(raw).map_err(serde::de::Error::custom))
        .collect()
}

/// The serde default for `work-remote-hosts`, from the one definition in [`crate::repo::host`].
fn default_work_remote_hosts() -> Vec<String> {
    crate::repo::host::DEFAULT_WORK_REMOTE_HOSTS
        .iter()
        .map(|h| (*h).to_string())
        .collect()
}

/// Reject an EMPTY `work-remote-hosts` list, loudly and by name.
///
/// An empty list is the one value whose meaning is genuinely ambiguous: it reads as "trust nothing",
/// which silently returns every alias user and every teammate to 0% enrichment coverage, and it
/// reads just as easily as "I meant to fill this in". The house rule is that defaults fail CLOSED,
/// and this one does (it would confer work from no host at all), but failing closed SILENTLY on a
/// value that is probably a mistake is worse than refusing to start.
fn de_work_remote_hosts<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let hosts = Vec::<String>::deserialize(deserializer)?;
    if hosts.is_empty() {
        return Err(serde::de::Error::custom(
            "work-remote-hosts must name at least one host; an empty list confers work scope from \
             nothing at all, which returns every teammate to 0% enrichment coverage. Remove the key \
             to get the default [github.com].",
        ));
    }
    // Padding is rejected, not trimmed. `HostPolicy::with_resolver` lowercases each entry but does
    // not trim, and `normalize_host` never emits leading whitespace, so `" github.com"` would match
    // nothing and hand the operator a silent 0% work-scope coverage. That silence is the exact
    // failure this deserializer exists to prevent, so it is a loud config error instead.
    if let Some(bad) = hosts.iter().find(|h| h.is_empty() || h.trim() != h.as_str()) {
        return Err(serde::de::Error::custom(format!(
            "work-remote-hosts contains an entry that is empty or padded with whitespace ({bad:?}); \
             a padded host can never match a parsed remote host"
        )));
    }
    Ok(hosts)
}

/// The default enrichment-coverage floor when `min-enrichment` is unset: half the window. Exposed
/// so `report` names this value rather than carrying its own copy of `0.5`.
pub const DEFAULT_MIN_ENRICHMENT: f64 = 0.5;

fn default_min_enrichment() -> f64 {
    DEFAULT_MIN_ENRICHMENT
}

/// Deserialize `min-enrichment`, rejecting anything outside `0.0..=1.0` BY NAME.
///
/// It is a FRACTION, not a percent, and that is the confusion worth failing loudly on: a reader who
/// writes `min-enrichment: 50` meaning "50%" would otherwise configure a floor no window can meet
/// and get the warning on every single run. The key is hardcoded into the message for the same
/// reason the render ceilings each carry theirs (see [`nonzero_ceiling`]).
fn de_min_enrichment<'de, D>(deserializer: D) -> std::result::Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f64::deserialize(deserializer)?;
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(serde::de::Error::custom(format!(
            "min-enrichment must be a finite fraction in 0.0..=1.0 (0.5 means 50%), got {value}"
        )));
    }
    Ok(value)
}

impl Default for Config {
    fn default() -> Self {
        Self {
            date_tz: DateTzConfig::default(),
            render: RenderConfig::default(),
            projects_dir: None,
            reindex_on_start: default_reindex_on_start(),
            stage_on_reindex: default_stage_on_reindex(),
            efficiency: EfficiencyConfig::default(),
            repo_root: RemovedKey,
            repo_roots: default_repo_roots(),
            min_enrichment: default_min_enrichment(),
            work_remote_hosts: default_work_remote_hosts(),
            reposlugs_ptns: default_reposlugs_ptns(),
        }
    }
}

/// The absent value of a removed config key. Its presence in the YAML is the only thing that can be
/// observed about it, and [`de_repo_root_renamed`] turns that into a load error, so the only value
/// that ever reaches a [`Config`] is `Default`.
///
/// Private: it is reachable only from a private field and a private deserializer, and a type whose
/// entire job is to fail deserialization has no business in `common`'s public API.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct RemovedKey;

/// Reject an old `repo-root:` key with the migration, rather than with `deny_unknown_fields`'
/// generic "unknown field" message.
///
/// This deserializer is called ONLY when the key is present (the field is `#[serde(default)]`), and
/// it never succeeds. There is deliberately no alias and no fallback read: a config that still says
/// `repo-root:` fails to load until it is edited, which is the loud signal. Silently accepting the
/// old spelling would leave two keys meaning one value indefinitely.
fn de_repo_root_renamed<'de, D>(deserializer: D) -> std::result::Result<RemovedKey, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // The value is consumed before erroring so the message is about the KEY, not about whatever
    // shape the old value happened to have.
    serde::de::IgnoredAny::deserialize(deserializer)?;
    Err(serde::de::Error::custom(
        "`repo-root` is now `repo-roots`, a list: replace `repo-root: /path` with `repo-roots: [/path]`",
    ))
}

/// The default clone roots when `repo-roots` is unset: `[<home>/repos]`.
///
/// With no `$HOME` at all this yields the relative `repos`, which rule 4 can never match against an
/// absolute cwd. That is the fail-closed answer: no attribution rather than a fabricated one.
///
/// NOT canonicalized and NOT existence-checked, unlike a configured root: a machine with no
/// `~/repos` must still run every clyde command, and there the only consequence is that rule 4 never
/// fires.
fn default_repo_roots() -> Vec<PathBuf> {
    vec![
        dirs::home_dir()
            .map(|h| h.join("repos"))
            .unwrap_or_else(|| PathBuf::from("repos")),
    ]
}

/// Validate an explicitly configured `repo-roots` list and expand each entry to both spellings.
///
/// Four checks, each a load-time error because each fails SILENTLY at use time:
///
/// - **The list is non-empty.** `repo-roots: []` is indistinguishable in effect from "no
///   attribution", and saying so at load beats discovering it from a report full of unattributed
///   sessions.
/// - **Each entry is absolute.** A relative root never matches an absolute cwd.
/// - **Each entry is an existing directory.** A typo'd root matches nothing, so rule 4 just stops
///   firing and attribution quietly degrades with no signal.
/// - **No entry's canonical form is a prefix of another's.** With roots `/repos` and
///   `/repos/tatari-tv`, the cwd `/repos/tatari-tv/clyde/src` takes the longer root and yields the
///   slug `clyde/src`. There is no tie-break that makes a nested pair mean one thing, so the pair is
///   refused, naming both. The check runs on CANONICAL paths: `[/home/me/repos, /data/code]` does
///   not overlap textually, but if `/data/code` is a symlink to `/home/me/repos/tatari-tv` the
///   canonical pair does, and matching both spellings would resurrect the exact ambiguity the
///   rejection exists to prevent.
///
/// The returned list carries each entry in both its configured and its canonical spelling, deduped
/// and in configured order. They coincide for a root that is not reached through a symlink, so the
/// common case returns exactly what was configured. Both are kept because the matchers are lexical
/// (`crate::repo::slug_under_roots` does pure path parsing, no filesystem) and because rule 4 runs
/// when the cwd is GONE, so a recorded cwd cannot be canonicalized retroactively to meet a
/// single-spelling root.
///
/// Each key is hardcoded into its message for the same reason the render ceilings each carry theirs
/// (see [`nonzero_ceiling`]).
fn de_repo_roots<'de, D>(deserializer: D) -> std::result::Result<Vec<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let configured = Vec::<PathBuf>::deserialize(deserializer)?;
    if configured.is_empty() {
        return Err(serde::de::Error::custom(
            "repo-roots must name at least one root; an empty list disables repo attribution entirely",
        ));
    }

    let mut canonical: Vec<PathBuf> = Vec::with_capacity(configured.len());
    for path in &configured {
        if !path.is_absolute() {
            return Err(serde::de::Error::custom(format!(
                "repo-roots entries must be absolute paths, got {}",
                path.display()
            )));
        }
        if !path.is_dir() {
            return Err(serde::de::Error::custom(format!(
                "repo-roots entries must be existing directories, but {} is not one",
                path.display()
            )));
        }
        // The `is_dir` stat above already touched the disk, so canonicalizing here is free. A
        // failure at this point is a race (the directory vanished between the two calls), and
        // falling back to the configured spelling is the honest answer: it is what was asked for.
        let real = path.canonicalize().unwrap_or_else(|_| path.clone());
        canonical.push(real);
    }

    for (i, a) in canonical.iter().enumerate() {
        for (j, b) in canonical.iter().enumerate() {
            if i == j {
                continue;
            }
            if a == b {
                return Err(serde::de::Error::custom(format!(
                    "repo-roots entries must be distinct, but {} and {} both resolve to {}",
                    configured[i].display(),
                    configured[j].display(),
                    a.display(),
                )));
            }
            if b.starts_with(a) {
                return Err(serde::de::Error::custom(format!(
                    "repo-roots entries must not nest, but {} is inside {} (resolved from {} and {}); \
                     a cwd under both has no single correct slug, so remove one",
                    b.display(),
                    a.display(),
                    configured[j].display(),
                    configured[i].display(),
                )));
            }
        }
    }

    let mut roots: Vec<PathBuf> = Vec::with_capacity(configured.len() * 2);
    for path in configured.into_iter().chain(canonical) {
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    Ok(roots)
}

/// The serde default for `reindex-on-start`: on. A one-shot startup reindex keeps the served
/// catalog current for the common case.
fn default_reindex_on_start() -> bool {
    true
}

fn default_stage_on_reindex() -> bool {
    true
}

/// The platform default projects root when `projects-dir` is unset: `~/.claude/projects`.
/// `dirs::home_dir()` is correct on every platform, and this is a Claude-owned path (not a clyde
/// XDG path). Mirrors `session::paths::claude_projects_dir`; `common` cannot depend on the
/// `session` crate, so the fallback is inlined here.
fn default_projects_dir() -> PathBuf {
    dirs::home_dir()
        .map(|h| h.join(".claude").join("projects"))
        .unwrap_or_else(|| PathBuf::from(".claude").join("projects"))
}

impl Config {
    /// The bare-date timezone interpretation for `--since`, as the pure-parser type.
    pub fn date_tz(&self) -> DateTz {
        self.date_tz.into()
    }

    /// The configured default output format for `report render` (`markdown` when unset).
    pub fn render_format(&self) -> FormatConfig {
        self.render.format
    }

    /// The configured model pin for every `report` LLM job ([`DEFAULT_MODEL`] when unset).
    pub fn render_model(&self) -> &str {
        &self.render.model
    }

    /// The configured output ceiling for the eval judge
    /// ([`DEFAULT_JUDGE_MAX_OUTPUT_TOKENS`] when unset).
    pub fn render_judge_max_output_tokens(&self) -> u32 {
        self.render.judge_max_output_tokens
    }

    /// The configured output ceiling for one prose slot ([`DEFAULT_SLOT_MAX_OUTPUT_TOKENS`] when
    /// unset).
    pub fn render_slot_max_output_tokens(&self) -> u32 {
        self.render.slot_max_output_tokens
    }

    /// The configured row count a long HTML table shows before its expander
    /// ([`DEFAULT_TABLE_TOP_N`] when unset).
    pub fn render_table_top_n(&self) -> usize {
        self.render.table_top_n
    }

    /// The configured heavy-model substrings ([`DEFAULT_HEAVY_MODELS`] when unset).
    pub fn render_waste_heavy_models(&self) -> &[String] {
        &self.render.waste.heavy_models
    }

    /// The configured short-session turn ceiling ([`DEFAULT_SHORT_SESSION_TURNS`] when unset).
    pub fn render_waste_short_session_turns(&self) -> u64 {
        self.render.waste.short_session_turns
    }

    /// The resolved projects root: the configured `projects-dir`, else the platform default
    /// `~/.claude/projects`.
    pub fn projects_dir(&self) -> PathBuf {
        self.projects_dir.clone().unwrap_or_else(default_projects_dir)
    }

    /// The `projects-dir` AS CONFIGURED, with no platform fallback substituted. `None` means the key
    /// is absent from `clyde.yml`.
    ///
    /// [`Self::projects_dir`] cannot answer this: it folds the config value and the platform default
    /// into one `PathBuf`, so a caller that must place config STRICTLY between a CLI flag and the
    /// platform default has no way to tell "the operator set this" from "nobody set anything". That
    /// three-level precedence is the whole point of `clyde::projects::resolve`, and collapsing it is
    /// how `cmd_reindex` came to skip config entirely while `mcp serve` honored it (register item 8).
    pub fn configured_projects_dir(&self) -> Option<&Path> {
        self.projects_dir.as_deref()
    }

    /// Whether `clyde mcp serve` runs a one-shot incremental reindex at startup (default `true`).
    pub fn reindex_on_start(&self) -> bool {
        self.reindex_on_start
    }

    pub fn stage_on_reindex(&self) -> bool {
        self.stage_on_reindex
    }

    /// The `efficiency:` scoring thresholds (all-defaults when the section is absent).
    pub fn efficiency(&self) -> &EfficiencyConfig {
        &self.efficiency
    }

    /// The clone roots repo attribution's rule 4 and the cwd anchor match against
    /// (`[<home>/repos]` when unset).
    ///
    /// A configured root appears here in both its configured and its canonical spelling; see
    /// [`de_repo_roots`]. Callers match a cwd against ALL of them and take the longest match.
    pub fn repo_roots(&self) -> &[PathBuf] {
        &self.repo_roots
    }

    /// The enrichment-coverage floor `report collect` warns below, as a fraction (`0.5` when unset).
    pub fn min_enrichment(&self) -> f64 {
        self.min_enrichment
    }

    /// The hosts a git remote may confer WORK scope from (`["github.com"]` when unset).
    pub fn work_remote_hosts(&self) -> &[String] {
        &self.work_remote_hosts
    }

    /// The reposlug patterns naming which repos count as Work (`["tatari-tv/*"]` when unset). Not
    /// yet read by the classifier; see [`DEFAULT_REPOSLUGS_PTNS`].
    pub fn reposlugs_ptns(&self) -> &[ReposlugPtn] {
        &self.reposlugs_ptns
    }
}

/// Load `clyde.yml` from the XDG config dir, falling back to defaults when the file is absent.
///
/// Resolution: `$XDG_CONFIG_HOME/clyde/clyde.yml`, else `$HOME/.config/clyde/clyde.yml`. A missing
/// file is the common case and is NOT an error. An *unreadable* or *malformed* file IS an error
/// (a typo'd key, thanks to `deny_unknown_fields`, surfaces loudly rather than silently widening
/// behavior).
pub fn load() -> Result<Config> {
    match config_path() {
        Some(path) => load_from(&path),
        // No HOME and no XDG_CONFIG_HOME: nothing to read, use defaults.
        None => Ok(Config::default()),
    }
}

/// Load from an explicit path. A nonexistent path yields defaults; any other error propagates.
fn load_from(path: &std::path::Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("failed to read config {}", path.display())),
    };
    serde_yaml::from_str(&text).with_context(|| format!("failed to parse config {}", path.display()))
}

/// The resolved path to `clyde.yml`, whether or not it exists.
///
/// Public so `clyde doctor` can report WHICH file it loaded. A diagnostic that prints settings
/// without naming their source leaves the operator guessing between a config they forgot about and
/// the built-in defaults, which is the exact confusion register item 8 came from.
pub fn config_file_path() -> Option<PathBuf> {
    config_path()
}

/// Path to `clyde.yml`: `<xdg-config>/clyde/clyde.yml`.
fn config_path() -> Option<PathBuf> {
    xdg_config_dir().map(|d| d.join(PROJECT).join(format!("{PROJECT}.yml")))
}

/// XDG config dir, honoring `$XDG_CONFIG_HOME` and falling back to `$HOME/.config`.
///
/// We deliberately do NOT use `dirs::config_dir()`: it honors `$XDG_CONFIG_HOME` only on Linux and
/// returns `~/Library/Application Support` on macOS, so config a user drops in `~/.config` would be
/// silently never found there. This resolves to the same XDG layout on every platform.
fn xdg_config_dir() -> Option<PathBuf> {
    crate::paths::xdg_config_dir()
}

#[cfg(test)]
mod tests;
