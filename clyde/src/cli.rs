//! Clap definitions for `clyde`. Parsing only; validation/dispatch lives in `main.rs`.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// Result ordering for `clyde session search`. Maps to the domain [`sessions::SortBy`] enum via
/// `From<SortOrder>`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default)]
#[clap(rename_all = "kebab-case")]
pub enum SortOrder {
    /// BM25 score primary, recency (modified DESC) as tiebreak. High-signal hits remain tiered
    /// above body hits.
    #[default]
    Relevance,
    /// modified DESC primary, BM25 score as tiebreak. Tiering is dissolved: the merged set is
    /// ordered globally by recency.
    Recency,
}

impl From<SortOrder> for sessions::SortBy {
    fn from(s: SortOrder) -> Self {
        match s {
            SortOrder::Relevance => sessions::SortBy::Relevance,
            SortOrder::Recency => sessions::SortBy::Recency,
        }
    }
}

#[derive(Parser)]
#[command(
    name = "clyde",
    about = "Catalog, search, and resume Claude Code sessions",
    version = env!("BUILD_VERSION"),
    arg_required_else_help = true,
)]
pub struct Cli {
    /// Log level (error, warn, info, debug, trace). The single common global; clyde passes it
    /// down to each absorbed tool. When unset, the `session` subtree defaults to `info` and the
    /// absorbed tools fall back to their own prior defaults.
    #[arg(short = 'l', long, global = true)]
    pub log_level: Option<String>,

    /// Override the sessions.db path (default: $XDG_DATA_HOME/clyde/sessions.db).
    #[arg(long, global = true)]
    pub db: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// The common globals clyde passes down to each absorbed tool's `run(args, globals)`.
    pub fn globals(&self) -> common::Globals {
        common::Globals {
            log_level: self.log_level.clone(),
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Catalog, search, and resume sessions.
    #[command(name = "session")]
    Sessions {
        #[command(subcommand)]
        command: SessionsCommand,
    },
    /// Per-host JSON usage report (was `cr`).
    Report(report::ReportArgs),
    /// Cost and usage tracking; statusline (was `ccu`).
    Cost(cost::CostArgs),
    /// Permission-hygiene hook and audit (was `claude-permit`).
    Permit(permit::PermitArgs),
    /// Session efficiency & behavior signals mined from the JSONL logs (cache reuse, tokens/cost,
    /// compaction, turn duration, interrupts, tool-error rate).
    Efficiency(efficiency::EfficiencyArgs),
    /// Migrate config/data/cache into one clyde home.
    Bootstrap(crate::bootstrap::BootstrapArgs),
    /// Health-check the migration and integrations.
    Doctor,
    /// Check for, install, or revert a newer released version of clyde.
    Update(renew::UpdateCmd),
    /// Serve, register, and bundle clyde's session-catalog MCP tools (local stdio MCP).
    ///
    /// `clyde mcp serve` speaks JSON-RPC on stdin/stdout for an MCP host (e.g. Claude Code); it is
    /// spawned, not run by hand. `register`/`unregister`/`status` self-manage the Claude config
    /// entry (`{"command":"<abs clyde>","args":["mcp","serve"]}`); `bundle` packages a `.mcpb`. The
    /// subcommand surface and stdio/logging discipline come from the shared `mcp-io` library.
    Mcp(mcp_io::McpCmd),
}

#[derive(Subcommand, Debug)]
pub enum SessionsCommand {
    /// Full-text search over sessions, ranked.
    Search(SearchArgs),
    /// List sessions by repo / date / tag / model.
    Ls(LsArgs),
    /// Resume a session in the directory it originally ran in.
    ///
    /// Takes a session id, a unique id prefix, or search terms. A single hex-and-dash arg that
    /// resolves to exactly one session resumes it; anything else runs the same search as
    /// `clyde session search`. One clean hit resumes it. Several hits, a lone any-term match, or a
    /// truncated result open an fzf picker; with no TTY on stdin they print the list and exit 1.
    /// With no query, the picker lists the most recent sessions, newest first.
    ///
    /// Resolves the session's recorded working directory, changes into it, and replaces the clyde
    /// process with `claude --resume <id>` (fork/exec). On exit you are returned to your original
    /// shell prompt and directory.
    ///
    /// To forward extra flags to `claude`, separate them with a literal `--`:
    ///
    ///   clyde session resume <query...> -- --model opus
    ///
    /// Omitting the `--` will cause a parse error; clyde does not interpret claude's flags.
    #[command(verbatim_doc_comment)]
    Resume(ResumeArgs),
    /// Move a session to another project directory.
    ///
    /// Relocates one Claude Code session so it files under `--to`: the transcript and its `<id>/`
    /// dir, the recorded primary `cwd`, the session's own path self-references, and the catalog row.
    /// Afterwards `claude --resume <id>` from the target, `/resume`, and `clyde session resume` all
    /// find it there.
    ///
    /// QUERY is an id, a unique id prefix, or search terms. An id-shaped argument (hex digits and
    /// `-`) must resolve to exactly one session: unlike `resume`, it never falls through to a text
    /// search. Every preflight refusal (a live session, an occupied destination, a cross
    /// work/personal move, ...) exits 1 before any session file is relocated. The lazy reindex may
    /// still refresh the catalog first; `--no-reindex` skips it. Prints
    /// `moved <id> <old-cwd> -> <new-cwd>`.
    #[command(verbatim_doc_comment)]
    Move(MoveArgs),
    /// Set tags on a session (replaces existing).
    Tag(TagArgs),
    /// Reindex the catalog (incremental).
    Reindex(ReindexArgs),
    /// Versioned JSON export contract: bulk metadata (incremental via `--cursor`) or one session's
    /// full record (`--id`, optionally with its parsed transcript body).
    Export(ExportArgs),
    /// Stage durable copies of dormant transcripts.
    Stage(StageArgs),
    /// Enrich dormant sessions with tags + summary.
    Enrich(EnrichArgs),
    /// Inspect or override a session's work/personal routing decision.
    Scope(ScopeArgs),
    /// Report enrichment health.
    Doctor,
}

/// `clyde session scope`: the operator surface for `sessions.scope_override`.
///
/// It exists because an override with no setter and no audit trail is a hole, not a hatch: the
/// earlier design said "operator-set" and specified nothing, which in practice means hand-editing
/// SQLite. Three verbs, one flag each, no subcommands: this is a one-verb tool with modes.
#[derive(clap::Args, Debug)]
pub struct ScopeArgs {
    /// The session to act on (id or unique prefix). Required by `--set` and `--clear`.
    #[arg(long)]
    pub session: Option<String>,
    /// Force this session's scope, beating every classification rule. Requires `--reason`.
    #[arg(long, value_parser = ["work", "personal"], ignore_case = true)]
    pub set: Option<String>,
    /// Remove an override, returning the session to whatever the rules decide.
    #[arg(long)]
    pub clear: bool,
    /// List every session carrying an override, with its reason, actor and timestamp. The audit
    /// surface `clyde doctor`'s override count points at.
    #[arg(long)]
    pub list: bool,
    /// Why. REQUIRED with `--set`: an unexplained routing flip is not auditable, and a rising
    /// override count is only worth reading if every row explains itself.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct SearchArgs {
    /// Search terms (space-separated; all terms must match).
    #[arg(required = true, num_args = 1..)]
    pub query: Vec<String>,
    /// Cap on results.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Include TTL-reaped (archived) sessions.
    #[arg(long)]
    pub include_archived: bool,
    /// Skip the lazy reindex that normally refreshes the catalog before querying.
    #[arg(long)]
    pub no_reindex: bool,
    /// Result ordering: relevance (BM25, default) or recency (most-recent first).
    #[arg(long, value_enum, default_value_t = SortOrder::Relevance, ignore_case = true)]
    pub sort: SortOrder,
}

#[derive(clap::Args, Debug)]
pub struct LsArgs {
    /// Substring match against the resolved repo attribution (e.g. `clyde` or `tatari-tv/clyde`).
    #[arg(long)]
    pub repo: Option<String>,
    /// Only sessions modified since this point: a relative span (e.g. 7d, 24h, 30m) or a date.
    #[arg(long)]
    pub since: Option<String>,
    /// Require this tag.
    #[arg(long)]
    pub tag: Option<String>,
    /// Substring match against the model id.
    #[arg(long)]
    pub model: Option<String>,
    /// Only sessions open right now in the herdr tab or workspace with this name.
    ///
    /// Matches the whole name, ignoring case. Fails if herdr is not running or nothing has that name.
    #[arg(long, value_name = "NAME")]
    pub herdr: Option<String>,
    /// Cap on rows.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Include TTL-reaped (archived) sessions.
    #[arg(long)]
    pub include_archived: bool,
    /// Skip the lazy reindex that normally refreshes the catalog before querying.
    #[arg(long)]
    pub no_reindex: bool,
}

#[derive(clap::Args, Debug)]
pub struct ResumeArgs {
    /// Session id, unique id prefix, or search terms. Omit to pick among the most recent sessions.
    #[arg(num_args = 0..)]
    pub query: Vec<String>,
    /// Skip the lazy reindex before resolving.
    #[arg(long)]
    pub no_reindex: bool,
    /// Extra flags forwarded verbatim to `claude` after `--resume <id>`.
    ///
    /// Requires a literal `--` separator before the flags:
    ///
    ///   clyde session resume <query...> -- --model opus
    ///
    /// Without `--`, clyde will reject flags it does not recognize. This is intentional:
    /// it prevents claude flags from being silently misinterpreted by clyde's own parser.
    #[arg(last = true, verbatim_doc_comment)]
    pub extra: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub struct MoveArgs {
    /// Session id, unique id prefix, or search terms. Omit to pick among the most recent sessions.
    #[arg(num_args = 0..)]
    pub query: Vec<String>,
    /// Target project directory. Must exist; it is canonicalized (Claude Code files by the physical path).
    #[arg(long, value_name = "DIR")]
    pub to: PathBuf,
    /// Skip the lazy reindex before resolving.
    #[arg(long)]
    pub no_reindex: bool,
}

#[derive(clap::Args, Debug)]
pub struct TagArgs {
    /// Session id or a unique prefix of it.
    pub id: String,
    /// Tags to set (space-separated; replaces any existing tags). Omit to clear all tags and
    /// reset provenance so a later `enrich` pass can re-tag the session.
    #[arg(num_args = 0..)]
    pub tags: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub struct ReindexArgs {
    /// Override the Claude projects dir (default: ~/.claude/projects).
    #[arg(long)]
    pub projects_dir: Option<PathBuf>,
    /// Clear the persisted repo attribution (`repo`/`repo-source`/`repo-rank`) for the named
    /// session(s), or every session when `--session` is omitted, then re-run resolution against
    /// current cwd / `repo-paths` state. The repair path a strictly-improving write requires: once
    /// a session's repo is persisted, only a HIGHER-confidence source can ever overwrite it, so a
    /// wrong first resolution needs an explicit operator reset.
    #[arg(long)]
    pub reresolve_repo: bool,
    /// Limit `--reresolve-repo` to these session ids (space-separated). Requires `--reresolve-repo`
    /// or `--clear-probe`.
    #[arg(long, num_args = 1..)]
    pub session: Option<Vec<String>>,
    /// Clear the recorded CONCLUSIVE probe outcome (`repo_probe`) for the named session(s), so the
    /// next pass re-observes and re-stamps if the cwd still declines. The recovery path for a stamp
    /// that is wrong.
    ///
    /// Requires `--session`, and is deliberately SEPARATE from `--reresolve-repo`: that flag
    /// re-derives attribution, which is computed, while the probe record is an OBSERVATION. Clearing
    /// it on the command every operator is told to run would re-open the retro-flip window on a
    /// routine invocation.
    #[arg(long)]
    pub clear_probe: bool,
}

#[derive(clap::Args, Debug)]
pub struct ExportArgs {
    /// Incremental cursor: only sessions with a revision strictly greater than this opaque value
    /// (from a prior envelope's `cursor` field). Separate from `--since`; passing both ANDs them.
    #[arg(long)]
    pub cursor: Option<i64>,
    /// Only sessions modified since this point: a relative span (e.g. 7d, 24h, 30m) or a date.
    /// Human-time filter on `modified`, distinct from `--cursor` (the opaque revision).
    #[arg(long)]
    pub since: Option<String>,
    /// Substring match against the resolved repo attribution (e.g. `clyde` or `tatari-tv/clyde`).
    #[arg(long)]
    pub repo: Option<String>,
    /// Require this tag.
    #[arg(long)]
    pub tag: Option<String>,
    /// Treat a session as dormant once idle this long (e.g. 7d, 24h); drives the `dormant` field.
    #[arg(long, default_value = "7d")]
    pub dormant_after: String,
    /// Include TTL-reaped (archived) sessions in the bulk listing.
    #[arg(long)]
    pub include_archived: bool,
    /// Cap on rows per page (bulk mode only). Consecutive pages keyed off the returned `cursor`
    /// concatenate with no gap and no overlap.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Export exactly one session by id (or unique prefix), instead of a bulk metadata page.
    /// Exclusive of the bulk filters above (`--cursor`/`--since`/`--repo`/`--tag`/`--limit`/
    /// `--include-archived`).
    #[arg(long)]
    pub id: Option<String>,
    /// With `--id`: include the parsed transcript body.
    #[arg(long)]
    pub with_body: bool,
    /// With `--id --with-body`: cap the body read at this many bytes (message-boundary safe, never
    /// mid-message).
    #[arg(long)]
    pub max_body_bytes: Option<usize>,
    /// Skip the lazy reindex that normally refreshes the catalog before querying.
    #[arg(long)]
    pub no_reindex: bool,
}

#[derive(clap::Args, Debug)]
pub struct StageArgs {
    /// Treat a session as dormant once idle this long (e.g. 7d, 24h). Default: Claude Code's
    /// `cleanupPeriodDays` less 7d, the same cutoff `clyde session reindex` stages at.
    #[arg(long)]
    pub dormant_after: Option<String>,
    /// Stage every non-archived session regardless of dormancy.
    #[arg(long)]
    pub all: bool,
}

#[derive(clap::Args, Debug)]
pub struct EnrichArgs {
    /// Enrich one session by id or prefix (manual; bypasses gating).
    pub id: Option<String>,
    /// Re-enrich every eligible session (overwrites manual tags).
    #[arg(long)]
    pub all: bool,
    /// Treat a session as dormant once idle this long (e.g. 7d, 24h).
    #[arg(long, default_value = "7d")]
    pub dormant_after: String,
    /// Preview the gate's decisions without sending anything off-machine.
    #[arg(long)]
    pub dry_run: bool,
    /// Dry-run only: write each redacted payload here for inspection.
    #[arg(long)]
    pub show_payload: Option<PathBuf>,
    /// Per-session attempt cap before a repeatedly-failing session stops being retried.
    #[arg(long, default_value_t = sessions::enrich::DEFAULT_MAX_ATTEMPTS)]
    pub max_attempts: i64,
    /// Halt the sweep once cumulative tokens (in + out) reach this budget.
    #[arg(long)]
    pub budget_tokens: Option<u64>,
}

/// The subcommand path whose help is being requested, or `None` when this is not a help
/// invocation. Recognizes both `clyde <path...> -h/--help` and clap's `clyde help <path...>`
/// form. Skips clyde's value-taking global flags so `clyde -l debug report --help` still maps to
/// `["report"]`; anchors on the positionals so `clyde session search report --help` maps to
/// `["session","search","report"]` (which matches no tool-bearing subcommand) rather than
/// `["report"]`.
///
/// Used to decide whether -- and which -- REQUIRED TOOLS `after_help` to attach. Those blocks spawn
/// a `--version` probe per tool, so they must be built only when that specific help is requested,
/// never on a normal run.
pub(crate) fn help_target(argv: &[String]) -> Option<Vec<String>> {
    // clyde's value-taking global flags: the following token is their value, not a subcommand.
    const VALUE_FLAGS: &[&str] = &["-l", "--log-level", "--db"];
    let mut positionals = Vec::new();
    let mut saw_help_flag = false;
    let mut i = 1; // skip argv[0] (program name)
    while let Some(arg) = argv.get(i) {
        if arg == "--" {
            break;
        }
        if arg == "-h" || arg == "--help" {
            // `--help` is an early-exit flag: clap renders help for the command parsed SO FAR and
            // ignores anything after it. So stop here -- `clyde --help report` targets root help
            // (no positionals yet), not report.
            saw_help_flag = true;
            break;
        } else if VALUE_FLAGS.contains(&arg.as_str()) {
            i += 2; // skip the flag and its value
            continue;
        } else if !arg.starts_with('-') {
            positionals.push(arg.clone());
        }
        i += 1;
    }
    // `clyde help <path...>` -- the help subcommand names its target explicitly.
    if positionals.first().map(String::as_str) == Some("help") {
        let path = positionals[1..].to_vec();
        return (!path.is_empty()).then_some(path);
    }
    // `clyde <path...> --help` -- the positionals ARE the target path.
    (saw_help_flag && !positionals.is_empty()).then_some(positionals)
}

#[cfg(test)]
mod tests;
