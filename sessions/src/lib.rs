#![deny(clippy::unwrap_used)]
#![deny(clippy::string_slice)]
#![deny(dead_code)]
#![deny(unused_variables)]

//! `sessions` is clyde's navigational layer: it indexes parsed [`session::ParsedSession`] records
//! into a local SQLite store (`sessions.db`) with dual FTS5 tables, and answers the "find /
//! resume my session" queries -- `search`, `ls`, `open`, `tag`, `reindex`.
//!
//! Lib-only and returns typed data; only the `clyde` binary prints.

pub mod db;
pub mod enrich;
pub mod export;
pub mod index;
pub mod llm;
pub mod lock;
pub mod mcp;
pub mod model;
pub mod relocate;
pub mod routing;
pub mod since;
pub mod stage;
pub mod transcript;

pub use db::{
    Db, EfficiencyWrite, EnrichSuccess, GateEvidence, OVERRIDE_PERSONAL, OVERRIDE_WORK, RelocateRow, RoutingSummary,
    ScopeOverride, SkipKey, Upsert,
};
pub use enrich::{EnrichOptions, enrich};
pub use export::{
    EXPORT_SCHEMA_VERSION, EnrichStatus, ExportBody, ExportBodyMessage, ExportContext, ExportEnvelope, ExportFilters,
    ExportRecord,
};
pub use index::{DestFacts, destination_facts, reindex, resolve_repos};
pub use llm::{ClaudeCli, Completer, ENRICH_MODEL, ENRICH_PROMPT_VERSION, LlmEnrichment, NARRATE_MODEL, Narrator};
pub use mcp::{SessionsMcpServer, build_server};
pub use model::{
    CatalogEntry, EfficiencyCandidate, EnrichDetail, EnrichStats, EnrichSummary, Fallback, Filters, MatchSource,
    ReindexStats, SearchHit, SearchResults, SessionRecord, SortBy, StageStats,
};
pub use relocate::{ScopeGate, ScopeRefusal, scope_gate};
pub use since::{DateTz, parse_since};
pub use stage::stage_dormant;
pub use transcript::{transcript_layout, transcript_layout_parts};
