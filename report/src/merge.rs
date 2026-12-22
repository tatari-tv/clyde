//! `report merge` -- combine multiple per-host `collect` JSON reports into one.
//!
//! Two schema decisions drive this module (both flagged in design review):
//!
//! 1. **Keep-both session keying.** A `collect` report keys its sessions in a
//!    `BTreeMap<String, SessionEntry>` by raw session id. Two hosts that happen to share a
//!    session id would COLLIDE -- one silently overwriting the other -- if merged on the raw key.
//!    We re-key every merged session to `"<host>/<session_id>"` so a same-id-different-host pair
//!    both survive. The host comes from the per-input report's own `host` field (the same value
//!    `collect` records), so the prefix is authoritative.
//! 2. **Recomputed totals.** The merged `totals` are RE-SUMMED from the merged session set, never
//!    blind-summed from each input's `totals`. Blind-summing would double-count any session that
//!    appears in more than one input; re-summing the actual entries is correct by construction.

use crate::cents::{self, to_cents};
use crate::config::{MergeConfig, Output};
use crate::outcome;
use crate::report::{ModelTokens, Report, SCHEMA_VERSION, SessionEntry, Totals, WINDOW_NOTE, session_cents_total};
use crate::{OutputDest, RunResult};
use efficiency::{RawCounters, finalize};
use eyre::{Context, Result};
use jiff::Timestamp;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Typed errors for the merge module. `report` is a workspace library, so per repo convention it
/// uses `thiserror` with a matchable enum rather than `eyre` strings -- consumers (and tests) can
/// discriminate `UnsupportedSchema` from `NoInputs` without parsing a `Display` string. The CLI
/// boundary (`merge::run`) maps these into the crate's `eyre` flow via `#[from]`.
#[derive(Debug, Error)]
pub enum MergeError {
    /// No input reports were given; there is nothing to merge.
    #[error("report merge: no input files given; nothing to merge")]
    NoInputs,

    /// An input is a schema this clyde does not merge. Every input must be the CURRENT schema, the
    /// lone input of a one-file merge included: a v2 artifact has no per-day buckets, and passing it
    /// through would hand `render` a file it then rejects for a reason the merge never stated.
    #[error(
        "report merge: {input} is schema v{found}, but this clyde merges schema v{expected}; re-run `clyde report collect` to regenerate it"
    )]
    UnsupportedSchema { input: String, found: u32, expected: u32 },

    /// Reading an input report from disk failed.
    #[error("failed to read report at {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// Parsing an input report's JSON failed.
    #[error("failed to parse report at {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Read, validate, and merge the configured input reports, then emit the merged report to the
/// configured destination (`-o <file>` or stdout). Returns the merged session count and where it
/// landed. The human "wrote N" note is the caller's (`report::run`) responsibility and goes to
/// stderr so a stdout JSON stream stays clean.
pub fn run(cfg: &MergeConfig) -> Result<RunResult> {
    log::debug!("merge::run: inputs={} output={:?}", cfg.inputs.len(), cfg.output);

    // The merge core returns the typed `MergeError`; map it into the crate's eyre flow at this CLI
    // boundary so the rest of the eyre-based crate is unaffected (`?` lifts it via `eyre::Report`'s
    // `From<E: std::error::Error>`).
    let reports = read_reports(&cfg.inputs)?;
    let merged = merge_reports(reports)?;
    let count = merged.totals.sessions;

    let json = serde_json::to_string_pretty(&merged).context("failed to serialize merged report to JSON")?;
    let dest = write_output(&cfg.output, &json)?;

    log::info!("merge::run: merged {} sessions to {}", count, dest);
    Ok(RunResult {
        sessions_emitted: count,
        output: dest,
    })
}

/// Only the version, read before anything else in an input.
#[derive(serde::Deserialize)]
struct SchemaProbe {
    #[serde(rename = "schema-version")]
    schema_version: u32,
}

/// Read and deserialize every input path into a [`Report`]. Zero inputs is a typed error (nothing
/// to merge); a single input is allowed (the merge is then an identity passthrough).
fn read_reports(inputs: &[PathBuf]) -> std::result::Result<Vec<Report>, MergeError> {
    log::debug!("merge::read_reports: count={}", inputs.len());
    if inputs.is_empty() {
        return Err(MergeError::NoInputs);
    }
    let mut reports = Vec::with_capacity(inputs.len());
    for path in inputs {
        let body = fs::read_to_string(path).map_err(|source| MergeError::Read {
            path: path.clone(),
            source,
        })?;
        // Gate on the version BEFORE the full parse, the same way `render` does: an older artifact
        // is named as the wrong schema, never surfaced as a serde error about some internal field.
        let probe: SchemaProbe = serde_json::from_str(&body).map_err(|source| MergeError::Parse {
            path: path.clone(),
            source,
        })?;
        if probe.schema_version != SCHEMA_VERSION {
            return Err(MergeError::UnsupportedSchema {
                input: path.display().to_string(),
                found: probe.schema_version,
                expected: SCHEMA_VERSION,
            });
        }
        let report: Report = serde_json::from_str(&body).map_err(|source| MergeError::Parse {
            path: path.clone(),
            source,
        })?;
        reports.push(report);
    }
    Ok(reports)
}

/// Combine the deserialized reports into one. Refuses any input that is not the current
/// `schema-version` (so the inputs are uniform by construction), re-keys sessions
/// to `"<host>/<session_id>"` (keep-both), recomputes totals from the merged set, and widens the
/// `since`/`until` window to the min/max across inputs. `host` becomes a multi-host marker.
///
/// **Single-input passthrough.** With exactly one input the merge is a TRUE identity: the input
/// report is returned UNCHANGED -- original (bare, un-re-keyed) session keys, original `generated`
/// timestamp, original `host`/`since`/`until`/`totals`. So a 1-input merge round-trips byte-for-
/// byte. Re-keying, re-summing, and a fresh `generated` only make sense when actually combining
/// two or more reports (the keep-both collision handling exists for that case alone).
pub(crate) fn merge_reports(reports: Vec<Report>) -> std::result::Result<Report, MergeError> {
    log::debug!("merge::merge_reports: inputs={}", reports.len());

    // Every input, the lone one included, must be the current schema. `read_reports` already
    // refuses an older file by path; this holds the same line for a caller handing reports in.
    for (index, report) in reports.iter().enumerate() {
        if report.schema_version != SCHEMA_VERSION {
            return Err(MergeError::UnsupportedSchema {
                input: format!("input {} ({})", index + 1, report.host),
                found: report.schema_version,
                expected: SCHEMA_VERSION,
            });
        }
    }

    // Single-input identity passthrough: hand back the lone input verbatim. `<[_; 1]>::try_into`
    // moves the single element out without any index/unwrap, and falls through (returning the Vec)
    // for any other length.
    let reports = match <[Report; 1]>::try_from(reports) {
        Ok([only]) => return Ok(only),
        Err(reports) => reports,
    };

    // Coverage rule (fail closed): the merged outcomes rollup is trustworthy only when EVERY
    // input ran extraction. An absent flag (`None`, a pre-Phase-4 JSON) is treated the same as
    // `Some(false)` -- a mixed-capability merge must never read as complete.
    let all_outcomes_enabled = reports.iter().all(|r| r.outcomes_enabled == Some(true));

    let mut sessions: BTreeMap<String, SessionEntry> = BTreeMap::new();
    let mut hosts: BTreeSet<String> = BTreeSet::new();
    let mut since: Option<Timestamp> = None;
    let mut until: Option<Timestamp> = None;
    let mut extra_notes: Vec<String> = Vec::new();
    let mut seen_notes: BTreeSet<String> = BTreeSet::new();

    for report in reports {
        hosts.insert(report.host.clone());
        since = Some(match since {
            Some(cur) => cur.min(report.since),
            None => report.since,
        });
        until = Some(match until {
            Some(cur) => cur.max(report.until),
            None => report.until,
        });
        // Union the inputs' notes, each attributed to the host that produced it. This used to be a
        // hardcoded `vec![WINDOW_NOTE]` that discarded every input note, which meant a per-host
        // report correctly stating "N sessions excluded, unrecoverable" merged into a multi-host
        // report that kept the PARTIAL spend and dropped the statement that it was partial. That
        // defeats `notes`, the one channel carrying "stated, never silently zeroed", on exactly the
        // multi-host path the team uses. `WINDOW_NOTE` is skipped here and re-added exactly once
        // below, since every input carries its own copy.
        for note in &report.notes {
            if note == WINDOW_NOTE {
                continue;
            }
            let attributed = format!("[{}] {note}", report.host);
            if seen_notes.insert(attributed.clone()) {
                extra_notes.push(attributed);
            }
        }
        for (sid, entry) in report.sessions {
            // Keep-both: re-key by host so same-id-different-host sessions both survive.
            // Per-session `outcomes` fields ride through untouched -- only the rollup is gated.
            // So do the per-day buckets: they stay on their session AFTER this collision step, so
            // daily spend is always a sum of per-session cents, never an input-level total that
            // could count a session twice.
            let key = format!("{}/{}", report.host, sid);
            sessions.insert(key, entry);
        }
    }

    let totals = recompute_totals(&sessions, all_outcomes_enabled);
    let host = multi_host_marker(&hosts);

    // since/until are always Some here: read_reports guarantees >= 1 input and the loop above sets
    // both on the first iteration.
    let since = since.unwrap_or_else(Timestamp::now);
    let until = until.unwrap_or_else(Timestamp::now);

    Ok(Report {
        schema_version: SCHEMA_VERSION,
        generated: Timestamp::now(),
        host,
        since,
        until,
        outcomes_enabled: Some(all_outcomes_enabled),
        // v2 merge disposition (design Phase 4): every per-session field (agent-type costs,
        // by-skill/by-mcp, cache/tool signals, the full `efficiency` passthrough) rides through
        // untouched under the re-keyed `<host>/<sid>` session, and the global ratios recompute from
        // the unioned raw counters (see `recompute_totals`). Nothing in v2 is un-mergeable, so no
        // field is silently zeroed -- and every input's own disclosures ride through host-attributed,
        // so an exclusion one machine reported cannot go missing from the merged artifact.
        notes: std::iter::once(WINDOW_NOTE.to_string()).chain(extra_notes).collect(),
        totals,
        sessions,
    })
}

/// Recompute `totals` by RE-SUMMING the merged session set (never blind-summing each input's
/// `totals`, which double-counts overlap). Per-model token counts are summed; per-model and
/// session-level spend is summed from the entries' own priced `spend-usd` fields (no re-pricing --
/// each input was priced at collect time and we trust those figures).
///
/// `outcomes_enabled` gates the outcomes rollup (fail closed, design D2): when `true` (every
/// input ran extraction), the rollup is rebuilt from the merged sessions with GLOBAL dedupe by
/// sha / PR url; when `false`, the rollup is absent entirely rather than a partial, misleadingly
/// authoritative-looking count.
fn recompute_totals(sessions: &BTreeMap<String, SessionEntry>, outcomes_enabled: bool) -> Totals {
    log::debug!(
        "merge::recompute_totals: sessions={} outcomes-enabled={}",
        sessions.len(),
        outcomes_enabled
    );

    let mut models: BTreeMap<String, ModelTokens> = BTreeMap::new();
    let mut model_cents: BTreeMap<String, i64> = BTreeMap::new();
    let mut untracked: BTreeSet<String> = BTreeSet::new();
    // Union of every merged session's raw counters, taken from the `efficiency` passthrough each v2
    // `SessionEntry` carries. The global ratios recompute from THIS union (ratio-of-sums), never an
    // average of the inputs' per-report ratios -- the Aggregation invariant across the merge seam.
    let mut grand = RawCounters::default();

    for entry in sessions.values() {
        grand.merge(&entry.efficiency.aggregate.raw);
        for name in &entry.untracked_models {
            untracked.insert(name.clone());
        }
        for (model, mt) in &entry.models {
            let acc = models.entry(model.clone()).or_default();
            acc.input += mt.input;
            acc.output += mt.output;
            acc.cache_5m_write += mt.cache_5m_write;
            acc.cache_1h_write += mt.cache_1h_write;
            acc.cache_read += mt.cache_read;
            acc.total += mt.total;
            if let Some(spend) = mt.spend_usd {
                *model_cents.entry(model.clone()).or_default() += to_cents(spend);
            }
        }
    }
    // Spend in whole cents, the same per-session cents `build_report` sums, so a merged artifact's
    // model rows and headline add up exactly as a single host's do.
    for (model, c) in &model_cents {
        if let Some(acc) = models.get_mut(model) {
            acc.spend_usd = Some(cents::to_dollars(*c));
        }
    }

    let outcomes = if outcomes_enabled {
        Some(outcome::rollup(sessions.values().map(|e| e.outcomes.as_ref())))
    } else {
        None
    };

    let grand_signals = finalize(grand);

    Totals {
        sessions: sessions.len(),
        spend_usd: cents::to_dollars(session_cents_total(sessions.values())),
        untracked_models: untracked.into_iter().collect(),
        models,
        outcomes,
        cache_read_share: grand_signals.cache_read_share,
        tool_error_rate: grand_signals.tool_error_rate,
    }
}

/// Multi-host marker for the merged report's `host` field. A single distinct host (e.g. a 1-input
/// identity merge, or several reports from the same host) keeps that bare host name; multiple
/// distinct hosts are joined `a+b+c` so the provenance is visible in the output.
fn multi_host_marker(hosts: &BTreeSet<String>) -> String {
    hosts.iter().cloned().collect::<Vec<_>>().join("+")
}

/// Emit the merged JSON to the configured destination: `-o <file>` writes atomically (temp +
/// rename in the target dir), omitting `-o` streams the JSON to stdout so `... | jq` works.
fn write_output(output: &Output, json: &str) -> Result<OutputDest> {
    match output {
        Output::File(path) => {
            write_file_atomic(path, json)?;
            Ok(OutputDest::File(path.clone()))
        }
        Output::Stdout => {
            let mut out = std::io::stdout().lock();
            out.write_all(json.as_bytes())
                .context("failed to write merged report JSON to stdout")?;
            out.write_all(b"\n")
                .context("failed to write trailing newline to stdout")?;
            Ok(OutputDest::Stdout)
        }
    }
}

/// Write `json` to `path` atomically, creating the output directory first.
///
/// The atomic write itself is [`common::write_atomic`], not a copy of it. This module used to
/// hand-roll the same temp-in-target-dir/flush/persist sequence, which meant `common`'s
/// permission-preservation step never reached `report merge`'s output: a rename would silently
/// strip an existing file's mode. Only the `create_dir_all` is local, because `common` requires the
/// parent to exist and `-o` may name a directory that does not yet.
///
/// The directory comes from [`common::atomic::parent_dir`], the same resolver `write_atomic` uses,
/// NOT from a local `parent().unwrap_or(".")`. A local copy is what broke `-o merged.json`: this
/// function defaulted a bare filename to `.` for `create_dir_all` while `write_atomic` rejected the
/// empty parent outright, so the two disagreed about the same path.
fn write_file_atomic(path: &Path, json: &str) -> Result<()> {
    let dir = common::atomic::parent_dir(path)?;
    fs::create_dir_all(dir).with_context(|| format!("failed to create output dir {}", dir.display()))?;
    common::write_atomic(path, json.as_bytes())
}

#[cfg(test)]
mod tests;
