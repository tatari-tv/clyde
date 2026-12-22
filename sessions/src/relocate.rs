//! The scope gate of `clyde session move`: a move may never carry a session across the
//! work/personal boundary.
//!
//! Both sides go through [`crate::routing::classify_row`], the classifier the enrich gate uses, so
//! "same scope" means what enrichment will later decide, not a proxy for it. Anchor equality was the
//! rejected alternative: it refuses valid moves (an unanchored checkout with a work origin into a
//! work-anchored dir) and admits the leak (two unanchored checkouts, personal origin into work).
//!
//! Design: `docs/plan/2026-12-02-clyde-session-move.md` (Preflight refusals, cross-scope; Resolved
//! Decisions on the scope gate and `scope_override`).

use std::fmt;
use std::path::Path;

use common::repo::ProbeOutcome;
use common::repo::host::{HostPolicy, HostResolver};
use eyre::{Result, eyre};
use log::debug;
use session::{Decision, ScopePolicy};

use crate::db::{Db, EvidenceRow, GateEvidence, ScopeEvidence, evidence_from_row};
use crate::index::DestFacts;
use crate::routing::{RowDecision, classify_row};

/// The gate's verdict on one proposed move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeGate {
    /// Both sides classify to the same scope. `evidence` is the source row exactly as the gate read
    /// it: `Db::relocate` takes it back and commits only while the row still holds it.
    Allowed {
        source: Decision,
        destination: Decision,
        evidence: GateEvidence,
    },
    /// The move must not happen; nothing has been written.
    Refused(ScopeRefusal),
}

/// Why the gate refused, typed so the CLI preflight can print it and exit 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRefusal {
    /// The source and destination classify to different scopes.
    CrossScope { source: Decision, destination: Decision },
    /// The destination's probe did not answer, so its scope cannot be established
    /// ([`DestFacts::classifiable`]).
    Unclassifiable { probe: ProbeOutcome },
    /// Same scope today, but the source's answer is settled and the destination's is provisional:
    /// a later pass (the efficiency pass filling the touch set, a remote appearing) may move the
    /// destination to the other scope, while the source's answer would have held.
    Provisional { source: Decision, destination: Decision },
}

impl fmt::Display for ScopeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CrossScope { source, destination } => write!(
                f,
                "refusing a cross-scope move: the session is {} (by {:?}) and the target is {} (by {:?})",
                source.scope.as_str(),
                source.basis,
                destination.scope.as_str(),
                destination.basis
            ),
            Self::Provisional { source, destination } => write!(
                f,
                "refusing the move: the session is settled {} (by {:?}) but the target's {} (by {:?}) is \
                 provisional and a later pass may reclassify it",
                source.scope.as_str(),
                source.basis,
                destination.scope.as_str(),
                destination.basis
            ),
            Self::Unclassifiable { probe } => write!(
                f,
                "refusing the move: the target's scope cannot be established (git probe: {})",
                probe.as_str()
            ),
        }
    }
}

/// Decide whether `session_id` may move to `target_cwd`, whose facts are `facts`
/// (`crate::index::destination_facts`).
///
/// - **Source:** the row as stored, `scope_override` included. The override is the operator's word
///   on what this session is.
/// - **Destination:** the same row's content evidence (touch set, `files_edited`) with the
///   destination's cwd, repo and routing facts, and NO override. Classified fresh, so an override can
///   never carry a session into the other scope.
/// - Refused when the scopes differ, when the destination cannot be classified, or when the source's
///   decision is settled and the destination's is not. A provisional destination answer can change
///   on a later pass (the touch set is filled by the efficiency pass, never by the lazy reindex), so
///   a settled-personal session moved under a provisional-personal answer could later read Work.
///
/// The destination evidence is exactly the row `Db::relocate` will leave behind minus the override,
/// so the gate decides on the stored state, not an approximation of it.
///
/// `Err` only for a catalog read failure, an absent row, or a non-UTF-8 target: never for a refusal.
pub fn scope_gate<R: HostResolver>(
    db: &Db,
    session_id: &str,
    target_cwd: &Path,
    facts: &DestFacts,
    scope_policy: &ScopePolicy,
    hosts: &mut HostPolicy<R>,
) -> Result<ScopeGate> {
    debug!(
        "relocate::scope_gate: session_id={session_id} target={} probe={}",
        target_cwd.display(),
        facts.probe.as_str()
    );
    let target = target_cwd
        .to_str()
        .ok_or_else(|| eyre!("target directory is not UTF-8: {}", target_cwd.display()))?;
    // ONE read of every source-side input, so the evidence handed back for the commit's
    // compare-and-swap is exactly what was classified.
    let gate_evidence = db
        .gate_evidence(session_id)?
        .ok_or_else(|| eyre!("session {session_id} is not in the catalog"))?;
    let evidence = evidence_from_row(
        session_id,
        &EvidenceRow {
            outcome_json: gate_evidence.outcome_json.clone(),
            repo_probe: gate_evidence.repo_probe.clone(),
            repo_host: gate_evidence.repo_host.clone(),
            repo_host_slug: gate_evidence.repo_host_slug.clone(),
            scope_override: gate_evidence.scope_override.clone(),
        },
    );

    if !facts.classifiable() {
        debug!(
            "relocate::scope_gate: session_id={session_id} refused, destination probe {}",
            facts.probe.as_str()
        );
        return Ok(ScopeGate::Refused(ScopeRefusal::Unclassifiable {
            probe: facts.probe.clone(),
        }));
    }

    let RowDecision { decision: source, .. } = classify_row(
        session_id,
        gate_evidence.cwd.as_deref(),
        gate_evidence.repo.as_deref(),
        gate_evidence.repo_source.as_deref(),
        &evidence,
        scope_policy,
        hosts,
    );

    let destination_evidence = ScopeEvidence {
        repo_probe: facts.repo_probe.clone(),
        repo_host: facts.repo_host.clone(),
        repo_host_slug: facts.repo_host_slug.clone(),
        scope_override: None,
        ..evidence
    };
    let RowDecision {
        decision: destination, ..
    } = classify_row(
        session_id,
        Some(target),
        facts.resolved.as_ref().map(|r| r.repo.as_str()),
        facts.resolved.as_ref().map(|r| r.source.as_str()),
        &destination_evidence,
        scope_policy,
        hosts,
    );

    debug!(
        "relocate::scope_gate: session_id={session_id} source={}/{:?}/settled={} destination={}/{:?}/settled={}",
        source.scope.as_str(),
        source.basis,
        source.settled,
        destination.scope.as_str(),
        destination.basis,
        destination.settled
    );
    if source.scope != destination.scope {
        return Ok(ScopeGate::Refused(ScopeRefusal::CrossScope { source, destination }));
    }
    if source.settled && !destination.settled {
        return Ok(ScopeGate::Refused(ScopeRefusal::Provisional { source, destination }));
    }
    Ok(ScopeGate::Allowed {
        source,
        destination,
        evidence: gate_evidence,
    })
}

#[cfg(test)]
mod tests;
