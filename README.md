# clyde

One CLI for your Claude Code tooling.

`clyde` is a Cargo workspace that absorbs four formerly-separate tools into a single binary that
dispatches subcommands over focused library crates (the `second-brain`/`sb` umbrella pattern). It
catalogs and searches Claude Code sessions, reports on them, tracks cost/usage, and manages
permission hygiene.

## Workspace

```
clyde/      thin umbrella bin: top-level CLI, dispatch, bootstrap, doctor (the only entry binary)
common/     the clyde-common surface: Globals passed from clyde down to each tool's run()
session/    shared core: locate ~/.claude/projects, parse JSONL, path resolution
sessions/   navigational layer: sessions.db (SQLite + dual FTS5): search / ls / resume / tag / reindex
report/     was claude-report     : JSON/markdown session reporting (lib)
cost/       was claude-cost-usage  : cost/usage + statusline installer (lib)
permit/     was claude-permit      : permission hygiene + PreToolUse hook (lib)
pricing/    was claude-pricing     : pricing data, JSONL parsing, cost math (lib `claude_pricing`, no bin)
```

## Command surface

```
clyde session  <search|ls|resume|move|tag|reindex|export|stage|enrich|scope|doctor>   # catalog
clyde mcp      <serve|register|unregister|status|bundle>                 # session-catalog MCP server
clyde report   <collect|render>                                          # was `cr`; render: markdown|pdf|html|marquee-html|marquee-markdown
clyde cost     <today|yesterday|daily|weekly|monthly|session|statusline|pricing>   # was `ccu`
clyde permit   <log|audit|suggest|report|clean|check|install|apply>      # was `claude-permit`
clyde bootstrap                                                          # migrate + repoint integrations
clyde doctor                                                             # health-check the migration
```

`clyde` owns one common global, `--log-level`, and passes it down to each tool.

## Finding sessions by herdr tab

If you run Claude Code inside [herdr](https://github.com/herdrdev/herdr), `clyde session ls --herdr <name>` lists the
sessions open in the tab or workspace with that name:

```
$ clyde session ls --herdr clyde
3f2a9c1e-...  clyde:main  Clyde/1
  2026-03-14  42 Add retry backoff to the reindex
```

The label after `<repo:branch>` is `workspace/tab`. A session open in several panes shows each
place, joined with `, `. `ls` and `search` label every open session, `resume` and `move` do the same
in their no-TTY listings, and piped JSON carries a `herdr` array of `{workspace, tab}` on those
sessions only.

What it covers:

- Sessions open in herdr right now, on this host. A closed tab cannot be found.
- herdr has to report session ids for Claude: a pane with no id gets no label and no match.
- The name matches a whole tab or workspace name, ignoring case. Unnamed tabs are numbers, so
  `--herdr 1` can return many sessions.
- `--herdr` combines with the other `ls` filters. If an open session under that name is left out
  (not in the catalog, archived, or removed by a filter or `--limit`), stderr says how many.

`--herdr` exits 1 when no tab or workspace has that name, or when herdr cannot be asked. Without
the flag, a missing or stopped herdr changes nothing, and a broken one adds one warning line on
stderr. The MCP server has no herdr lookup.

## Moving sessions

`clyde session move <id|prefix|terms> --to <dir>` relocates one Claude Code session so it files
under the target project directory. Afterwards `claude --resume <id>` from the target, the
`/resume` picker, and `clyde session resume` all find it there.

What moves: the transcript and its `<id>/` directory (including `subagents/`), the recorded primary
`cwd` (exact matches of the session's first top-level `cwd` only), the session's own path
self-references, and the catalog row.

What does not move:

- A session open in a running Claude Code process (refused).
- Other paths inside tool calls and tool output: that is history.
- Nested `cwd` values and top-level `cwd` values other than the primary cwd.
- Claude Code's own state: `.config.json` `projects[...]`, `history.jsonl`, per-project `memory/`.
- A session across the work/personal scope boundary (refused).
- Staged-only (TTL-reaped) sessions, and bulk moves.

`move` is CLI-only. The sessions MCP server stays read-only.

Every preflight refusal is read-only: it happens before the move changes anything and exits 1.
(The lazy reindex every `clyde session` command runs still happens first and may refresh the
catalog from disk; `--no-reindex` skips it.) Refusals include: `--to` is not an
existing directory; `CLAUDE_CODE_PROJECT_DIR_NAME` is set; another move or a reindex of the same
session is running (a reindex skips a session while its move runs, and a later reindex picks it
up); the session is live (a `<claude-dir>/sessions/<pid>.json` names it); a transcript or a
registry entry is not a regular file; the session has no live transcript or no recorded
`cwd`; the destination project dir already holds that session id; the target's encoded name
collides with the source's for a different directory; the source and destination scopes differ;
the session's scope is settled but the target's is still provisional (a later pass could
reclassify it).

Exit codes:

- `0`: moved, or already in the target. Post-commit cleanup problems warn on stderr and name each
  leftover path.
- `1`, preflight refusal: nothing changed.
- `1`, failure after preparation started (writing the copies, the pre-commit re-check, or the
  catalog commit): the prepared destination copies are rolled back and the source is untouched.
  If the rollback cannot remove everything, stderr names each path left at the destination.
- `1`, the move failed before its commit but the catalog already points at the prepared copy:
  both copies are kept, stderr names both paths and says the catalog points at the destination.
  The per-session lock keeps a reindex away from a running move, so this is a safety net.
- `1`, the source grew after the commit: both copies are kept and the catalog points at the
  destination.
- `2`: usage errors (clap).

An id-shaped argument must resolve to exactly one session and
never falls through to a text search. Search terms never select a session on their own, even with
a single hit: with a TTY the hits go to the picker, without one they are printed and the move exits 1. `--no-reindex` skips the lazy reindex.

```
$ clyde session move 3f2a9c1e --to ~/repos/tatari-tv/clyde
moved 3f2a9c1e-... /home/me/old-dir -> /home/me/repos/tatari-tv/clyde
```

## External tools in `--help`

Subcommands that shell out to external binaries (not linked libraries) advertise them, with live
install status, in a `REQUIRED TOOLS` block at the end of their `--help`: `clyde report` (persona,
pandoc, marquee, git, jq), `clyde session resume` (claude, fzf), `clyde permit apply` (rkvr), and
`clyde bootstrap` (systemctl). The probes run only when that specific `--help` is requested or
`clyde doctor` runs, never on any other invocation. `clyde doctor` lists all of them in one REQUIRED TOOLS block, and the root
`clyde --help` points there. A missing tool never fails `doctor`'s exit. Rendering lives in
`common::tools`.

## Report formats

`clyde report render --format` takes `markdown` (default), `pdf`, `html`, `marquee-markdown` or
`marquee-html`. `html` is one self-contained dashboard page; `marquee-html` publishes it. After
upgrading, run `clyde session reindex` and re-collect: schema-v2 report JSON is rejected. Details
in `report/README.md`.

## Log paths

`clyde report` / `clyde cost` / `clyde permit` all log to the unified
`$XDG_DATA_HOME/clyde/logs/<tool>.log` location (see
`docs/design/2026-07-03-deep-dive-remediations.md`, Decision D3), instead of the old per-tool
legacy dirs (`claude-report/logs/`, `ccu/logs/`, `claude-permit/logs/`). Old log *content* is not
migrated (logs are disposable diagnostics), so the legacy dirs are left in place; `clyde doctor`
lists them informationally if present. Every `--help` renders the live path, never a hardcoded
string.

The pre-merge standalone tools (`claude-report`/`cr`, `claude-cost-usage`/`ccu`, `claude-permit`)
and their compat shims have been removed: everything is reached through `clyde` subcommands.
`clyde bootstrap` repoints the live integrations (statusline, PreToolUse hook, enrich timer) from
the old binaries to `clyde`.

## Install

```bash
./install.sh        # installs the clyde umbrella binary
clyde bootstrap     # migrate config/data under one clyde home; repoint statusline/hook/timer
clyde doctor        # verify every integration now resolves to clyde
```

`bootstrap` is idempotent and fail-safe: it migrates data/config first (including a WAL-safe move
of the permit events DB and a merge of the ccu/cr pricing overrides), then repoints the live
integrations (ccu statusline, permit hook in global + local `settings.json`, and the enrich
systemd user timer). Every file is backed up to `<path>.clyde.bak` before it is rewritten.
`doctor` exits non-zero while any integration still resolves to an old binary name or any tool's
state still lives only at a legacy path. It also reports each tool's log location and, purely
informationally (never affecting the exit code), any legacy log dirs still present on disk.

### Pre-rename (`klod`) state: migration retired

`clyde` was called `klod` before the umbrella merge. As of the release after v0.18.0, **`bootstrap`
no longer migrates pre-rename state**: the `~/.config/klod` and `~/.local/share/klod` moves and the
`klod-enrich.*` unit rename are gone.

`doctor` still DETECTS all of it and still fails loud, naming each offending path. A host that has
never run `bootstrap` since the rename must therefore:

1. install a pre-retirement `clyde` (v0.18.0 or earlier),
2. run `clyde bootstrap` there to migrate, then
3. upgrade again.

`bootstrap` on such a host reports `0 steps`: it genuinely cannot help, and `doctor` is the one
channel that says so. Every other legacy state (`ccu`, `claude-permit`, a drifted enrich unit) is
still migrated and repaired by `bootstrap` as before.

## Data layout (XDG)

Everything lives under one clyde home:

```
$XDG_DATA_HOME/clyde/sessions.db     # the session index (rebuildable: delete + reindex)
$XDG_DATA_HOME/clyde/events.db       # permit events (moved from claude-permit, WAL-safe)
$XDG_DATA_HOME/clyde/staged/         # durable transcript copies (TTL insurance; see "Reaped transcripts")
$XDG_DATA_HOME/clyde/logs/clyde.log  # clyde's own log
$XDG_DATA_HOME/clyde/logs/cost.log   # was ccu/logs/ccu.log
$XDG_DATA_HOME/clyde/logs/permit.log # was claude-permit/logs/claude-permit.log
$XDG_DATA_HOME/clyde/logs/report.log # was claude-report/logs/claude-report.log
$XDG_CONFIG_HOME/clyde/clyde.yml     # top-level clyde config (report `date-tz`, `render.format` default)
$XDG_CONFIG_HOME/clyde/permit.yml    # permit config (was claude-permit/)
$XDG_CONFIG_HOME/clyde/cost.yml      # cost config (was ccu/ccu.yml)
$XDG_CONFIG_HOME/clyde/pricing.json  # merged pricing override (was ccu/ + cr/)
```

`clyde.yml` is optional and strict (`deny_unknown_fields`): a missing file is all-defaults, but a
typo'd key is a hard error. Today it carries `date-tz` (how `report collect --since <date>`
interprets a bare date), `repo-roots` (below), `work-remote-hosts` (below), `reposlugs-ptns`
(below), `min-enrichment` (below), a `render:` section (below), and an `efficiency:` section
(below) with the thresholds `clyde efficiency` scores sessions against. An annotated
[`clyde.yml.example`](clyde.yml.example) at the repo root documents every key; copy it to
`~/.config/clyde/clyde.yml` and uncomment what you want to override.

```yaml
# ~/.config/clyde/clyde.yml
repo-roots: [/home/you/repos]     # where <org>/<repo> clones live; default [<home>/repos]
work-remote-hosts: [github.com]   # hosts a git remote may confer WORK scope from; default [github.com]
reposlugs-ptns:                   # reposlug patterns naming which repos count as WORK
  - tatari-tv/*
  - scottidler/dotfiles
  # - "!tatari-tv/some-personal-repo"   # exclude: quote it, a bare leading `!` is a YAML tag
min-enrichment: 0.5                # enrich-coverage floor report collect warns below; default 0.5
```

`repo-roots` is a LIST (a teammate can run more than one clone tree, e.g. `~/code/work` and
`~/wt`) and is used twice by repo attribution. It is the last resort: when a session's working
directory is gone and clyde has never seen it alive, a cwd matching `<root>/<org>/<repo>[/...]`
under any configured root is *guessed* to be that repo, and the guess is labeled as one
(`repo-source: path-guess`) rather than presented as fact. Before that guess, it is also how a
session that ran outside any repo (a `$HOME` or temp-dir working directory) is attributed to the
repo it actually edited files in (`repo-source: files-touched`), by matching each edited file's
directory against the same shape. Matching is confined to these roots, so an arbitrary path cannot
manufacture an org. Each explicitly set entry must be an absolute path and an existing directory, or
the config fails to load; the default (`[<home>/repos]`) is not existence-checked, and on a machine
with no `~/repos` the only consequence is that neither rule fires.

`work-remote-hosts` names the hosts a git remote may confer WORK scope from (default
`[github.com]`); a shop running GitHub Enterprise on another hostname adds it here. An SSH `Host`
alias is resolved against this list rather than compared literally, so `git@github-work:org/repo`
still confers work when the alias points at an allowed host. The list must name at least one host:
`[]` is rejected at load rather than silently conferring work from nothing.

`reposlugs-ptns` is the ONE source of which repos count as work: a list of reposlug patterns,
`<owner>/*` (every repo under that owner) or `<owner>/<repo>` (exactly one), with a leading `!`
marking an EXCLUDE (exclude always wins over include, regardless of list order). Matching is
case-insensitive per segment. Absent key, or no `clyde.yml` at all, resolves to the built-in
`["tatari-tv/*"]`; a PRESENT key REPLACES that default outright (no merge), so `reposlugs-ptns: []`
means zero repos are work. A bare `!owner/repo` entry must be quoted (`"!owner/repo"`): unquoted,
YAML reads a leading `!` as a tag and the entry silently parses as an empty string, which is
rejected at load with a hint to quote it. `clyde doctor` prints the normalized, sorted list under
`reposlugs-ptns:` (`none` for `[]`), so a typo'd or forgotten pattern is visible without reading the
classifier's decisions one row at a time. See
`docs/design/2026-09-27-reposlugs-ptns-from-config.md` for the full policy (owner-wide vs. named
repos, how excludes interact with the cwd anchor and the git remote).

`min-enrichment` is a FRACTION, not a percent: `0.5` means 50%, and `min-enrichment: 50` is rejected
at load. When fewer than this share of a window's sessions carry an enrich summary, `report collect`
warns on stderr naming the gap and still writes the artifact. The report's themes are meant to cite
session summaries; below the floor they fall back to session titles, which are written from the
opening exchange and say little about what the session produced. Override per run with
`report collect --min-enrichment <fraction>`; raise coverage with `clyde session enrich`.

### Enrich cost baseline, and the two canary thresholds

Measured on the 2026-07-30 recovery sweep, over the keyless `claude` CLI transport with
`MAX_THINKING_TOKENS=0`:

| measure | baseline |
|---|---|
| wall clock per enriched row | ~6.3s |
| output tokens per enriched row | ~139 |
| cost per 100 sessions | ~$2.05 |

**Re-check these after every `claude` upgrade.** `MAX_THINKING_TOKENS` is undocumented in the
`claude` binary, so if a release stops honoring it, enrichment keeps succeeding and simply gets ~3x
dearer and ~9x slower: a silent cost regression, not a failure. The two thresholds that say it
happened:

- **output tokens per row back into the thousands** (the pre-suppression measurement was 5,798)
- **per-call wall clock back to ~52s**

Either one means reasoning is being billed again. `clyde session enrich` logs `tokens_out` per row at
debug, and the `tokens_in`/`tokens_out` columns in `sessions.db` are durable, so the check is a query,
not a re-measurement.

The `render:` defaults for `report render` (all optional; a missing section is all-defaults):

```yaml
# ~/.config/clyde/clyde.yml
render:
  format: markdown                   # default --format when the flag is omitted
  model: claude-opus-4-8             # model pin for the prose slots and the eval judge
  slot-max-output-tokens: 1500       # output ceiling for ONE prose slot
  judge-max-output-tokens: 32000     # output ceiling for the eval judge
```

Each ceiling bounds how much output its job may produce. Raise one if a job is refused for exceeding
its budget; the error names the key that governs it. `0` is rejected at load.

The slot ceiling is small on purpose. **Rust writes the entire report** -- every table, every figure,
every chart -- and the model only fills a handful of short prose sections, referencing figures as
placeholders the binary substitutes. A slot is a few sentences, so a model that starts writing a whole
document hits this ceiling instead of billing for one.

`report render`'s prose needs **no credential at all**: it shells out to the locally installed
`claude` CLI and uses the Claude Code login you already have. There is no other transport to fall
back to, so a missing or logged-out `claude` fails loudly naming the install-and-login remedy rather
than silently degrading.

A render **cannot fail because of the prose**. With no transport at all, or with every slot
misbehaving, the prose sections come out empty, a WARN says so, and the full data report is still
written. That is also the offline story: the deterministic half needs no model.
See [`report/README.md`](report/README.md) for the full transport rules.

The `efficiency:` thresholds (all optional; a missing section is all-defaults):

```yaml
# ~/.config/clyde/clyde.yml
efficiency:
  cache-read-share-floor: 0.6      # cache-read share below this flags cache waste (eligible sessions only)
  tool-error-rate-ceiling: 0.05    # tool-error rate above this flags the session error-prone
  auto-compaction-flag: true       # any auto-compaction raises a flag (ran the context to the wall)
  minimum-total-tokens: 20000      # eligibility gate: below this, no cache-waste flag (too small to reuse cache)
  minimum-turns: 3                 # eligibility gate: fewer turns can't structurally reuse cache
```

The two `minimum-*` gates also govern `clyde efficiency --worst N`: ineligible short one-shots are
never ranked as "worst," since a structurally-low cache-read share there is expected, not waste.

`clyde efficiency session <id> --narrate` adds a one-paragraph LLM prose verdict on *why* the
session was (in)efficient, alongside the numbers (nothing is removed; JSON gains a `narrative`
field, the human/YAML view gets a `narrative:` block). It needs a logged-in `claude` on PATH and
makes one LLM call; without the flag nothing touches the network. The model only phrases the
Rust-computed facts: it is handed pre-formatted display strings, not raw numbers, and any prose
that introduces a figure absent from those facts is rejected.

Config readers prefer the clyde location and fall back to the legacy path until `bootstrap`
migrates, so a tool invoked before bootstrap still finds its existing state. Raw transcripts are
never copied here; they stay Claude-owned and are referenced.

## MCP server

`clyde mcp serve` exposes the catalog's read paths (`sessions_search`, `sessions_ls`,
`session_open`, `session_grep`, `session_read`) to a Claude agent over the Model Context Protocol
(stdio, JSON-RPC). It is spawned by the MCP host, not run by hand; stdout is reserved for protocol
frames. The `mcp` subcommand surface (serve/register/unregister/status/bundle), stdio + logging
discipline, self-registration, and the `.mcpb` bundle come from the shared `mcp-io` library.

Register it into Claude Code (no more manual `claude mcp add`):

```bash
clyde mcp register --target user      # write the stdio entry into ~/.claude.json
clyde mcp status                      # show where it is registered
clyde mcp unregister --target user    # remove it
clyde mcp bundle                      # package a .mcpb for Claude Desktop / Cowork
```

`register` writes a `current_exe()`-derived entry: `{"command":"<abs clyde>","args":["mcp","serve"]}`.

**Upgrading from a build that had `clyde session serve`:** the MCP subcommand moved to the top
level (`clyde session serve` -> `clyde mcp serve`), so any existing `claude mcp add clyde ... session
serve` entry is now stale. Run `clyde mcp register --target user` UNCONDITIONALLY after upgrading,
it overwrites the stale entry in place (`register` is idempotent and derives the value from the
current binary). Do not rely on `clyde mcp status` to detect staleness: it only checks that the key
is present, not that its `command`/`args` are current.

`clyde mcp serve` takes no flags (an MCP host spawns it with fixed args), so its `projects-dir` and
`reindex-on-start` come from `~/.config/clyde/clyde.yml` (defaults: `~/.claude/projects`, `true`):

```yaml
# ~/.config/clyde/clyde.yml
projects-dir: ~/.claude/projects   # where transcripts live (default)
reindex-on-start: true             # one-shot incremental reindex at startup (default)
```

The startup reindex is synchronous: `initialize` answers only after it finishes. On a large
catalog an incremental pass takes over a minute (about 90 s for 262k transcripts), which exceeds the
MCP host's connect timeout (30 s in Claude Code), so the server fails to connect. For a large
catalog, set `reindex-on-start: false` and keep the catalog fresh with a scheduled
`clyde session reindex` (see "Reaped transcripts, staging", below). The server never reindexes
after startup, so with the flag off its index is as fresh as the last scheduled run.

## Resuming sessions

`clyde session resume <id>` opens a session in the directory it originally ran in, in one step -
no shell function, no `.zshrc` change, no symlink. clyde resolves the session's recorded working
directory, changes into it, and replaces its own process with `claude --resume <id>` (fork/exec).
When `claude` exits you are returned to your original shell prompt and directory.

```bash
clyde session resume 3bc0a20d                  # resume in original directory, default model
clyde session resume 3bc0a20d -- --model opus  # forward --model opus to claude
clyde session resume <query...>                # search terms instead of an id
clyde session resume                           # pick among the most recent sessions
clyde session resume marquee publish -- --model opus
```

The `--` before any claude flags is required: `clyde session resume <id> --model opus` (no `--`)
will produce a parse error. This is intentional - clyde does not parse claude's flags.

A single argument that is a full id or a unique id prefix resolves directly. `clyde session ls` or
`clyde session search` show ids. Anything else (several words, a word that is not hex, an ambiguous
prefix) is treated as search terms and runs the same search as `clyde session search`:

- No match: `✗ no session matches "<query>"`, exit 1.
- One match: prints `→ resuming <short-id>  <repo:branch>  <title>` to stderr and resumes it. A
  lone match that only hit some of the words (any-term fallback), or one from a truncated result
  set, goes to the picker instead, never straight to claude.
- Several matches: an `fzf` picker opens, one row per session, with the summary (or first prompt)
  and the matching snippet in a preview pane. The header names the match count, notes an any-term
  fallback when no session matched every term, and flags a truncated result set. Enter resumes the
  chosen row (no announce line, you just picked it). Esc or Ctrl-C prints `✗ cancelled` and exits 130.
- Picker cases with no TTY on stdin: prints the matches exactly as `clyde session search` would
  (the `SearchResults` JSON when stdout is piped, the listing when it is a terminal), then
  `✗ N sessions match; pass an id` (or `✗ more than N sessions match (list truncated); refine the
  query or pass an id` when the list was truncated) and exits 1. Nothing is launched.

With no query, `clyde session resume` opens the same picker over the 50 most recent unarchived
sessions, newest first. It always opens the picker, even for one session; an empty catalog prints
`✗ no sessions in the catalog` and exits 1. With no TTY on stdin it prints the list as
`clyde session ls` would, then `✗ listed the N most recent sessions; pass an id or search terms`,
and exits 1.

The picker needs `fzf` on PATH. If it is missing, resume fails loudly (`✗ fzf not found on PATH`)
and exits 1; a clean one-match result and the id path never need it. clyde clears `FZF_DEFAULT_OPTS` and
`FZF_DEFAULT_OPTS_FILE` for the child, so a personal fzf config cannot auto-select a row.

## Reaped transcripts, staging, and what `archived` means

Claude Code eventually deletes a session's JSONL from `~/.claude/projects`. clyde records that as
`archived` on the catalog row, and `archived` means exactly one thing: **the live transcript is no
longer on disk.** It never means the session did not happen, and it never means the session cost
nothing.

- **Every cost surface prices reaped sessions from their staged copies.** `clyde report collect`,
  `clyde cost`, and `clyde efficiency` all resolve a session's bytes live-first, then staged. A
  session whose live transcript is gone still contributes its full spend as long as
  `$XDG_DATA_HOME/clyde/staged/` holds a copy.
- **A session with no bytes anywhere is stated, never rendered as $0.** If both the live transcript
  and the staged copy are gone, that spend is unrecoverable: no re-run can price it. `report collect`
  EXCLUDES the row (an all-zero entry would corrupt every ratio-of-sums total), names the count in
  the artifact's `notes`, and still exits 0. `clyde session reindex` reports the same rows as
  `unrecoverable`, so `candidates == computed + unrecoverable` always balances.
- **`clyde report merge` carries those disclosures through**, prefixed with the host that produced
  them, so a multi-host total never looks complete when one machine lost sessions.

Two operational notes:

1. **Run `clyde session reindex` on a timer so staging beats the TTL.** `reindex` stages every
   transcript idle for Claude Code's `cleanupPeriodDays` less 7 days, before pricing, so a durable
   copy exists before Claude Code can reap it and no copy is made of a session the TTL is nowhere
   near (30d default -> staged after 23d idle; 365d -> after 358d). The window is the managed
   settings under `/etc/claude-code` (`CLYDE_MANAGED_SETTINGS_DIR` overrides the path) when they set
   it, else the SHORTEST of `~/.claude/settings.json` and the `.claude/settings{,.local}.json` of
   every cataloged session dir and every `<org>/<repo>` clone under `repo-roots`, each read at
   every level up to its git root (Claude Code takes the local file from the git root for a
   session in a subdirectory): Claude Code honors
   the key in project files too, so one repo can set a shorter window than the user file, even a
   fresh clone that has no sessions yet. A project outside both is not seen until its first session
   is reindexed. When any of those files is unreadable or invalid (a settings path that is not a
   regular file, or is over 1 MiB, counts as unreadable and is never read), it counts as 7d, so
   staging waits at most 7d unless a readable window is shorter still. An unreadable catalog
   does the same: the window comes from the files that can be read, capped at 7d. `clyde bootstrap --install-timer` installs a `clyde-reindex` timer that
   does this every 6h, and `clyde doctor` reports whether that timer is present and the cutoff in
   force. Without it, sessions keep aging into the permanently-unpriceable state. `clyde session
   stage` uses the same cutoff by default and remains the manual, tunable entry point
   (`--dormant-after`, `--all`).

   **macOS has no systemd, so `--install-timer` does not apply.** Schedule the same command with a
   launchd agent. Save this as `~/Library/LaunchAgents/com.user.clyde-reindex.plist`, using the
   absolute path from `command -v clyde` (launchd's `PATH` is minimal). Also replace both log paths
   (`/Users/YOU/...`) with writable absolute paths under your home directory, or launchd cannot
   write the job's output:

   ```xml
   <?xml version="1.0" encoding="UTF-8"?>
   <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
   <plist version="1.0">
   <dict>
       <key>Label</key><string>com.user.clyde-reindex</string>
       <key>ProgramArguments</key>
       <array>
           <string>/absolute/path/to/clyde</string>
           <string>session</string>
           <string>reindex</string>
       </array>
       <key>StartCalendarInterval</key><dict><key>Minute</key><integer>15</integer></dict>
       <key>RunAtLoad</key><true/>
       <key>Nice</key><integer>10</integer>
       <key>ProcessType</key><string>Background</string>
       <key>StandardOutPath</key><string>/Users/YOU/Library/Logs/clyde-reindex.log</string>
       <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/clyde-reindex.log</string>
   </dict>
   </plist>
   ```

   ```bash
   plutil -lint ~/Library/LaunchAgents/com.user.clyde-reindex.plist
   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.user.clyde-reindex.plist
   launchctl print gui/$(id -u)/com.user.clyde-reindex   # state, last exit code
   ```

   To stop the scheduled reindex, unload the agent (it loads again at next login while the plist
   stays in `~/Library/LaunchAgents`):

   ```bash
   launchctl bootout gui/$(id -u)/com.user.clyde-reindex
   ```

   This runs hourly at :15; unlike `StartInterval`, a run missed during sleep fires once on wake.
   launchd does not inherit your shell environment: if you set `XDG_CONFIG_HOME` or
   `XDG_DATA_HOME` there, add them under `EnvironmentVariables` in the plist, or the job reads a
   different config and catalog than your shell does.

   Each run reindexes, stages dormant transcripts, and prices the new rows, so `staged/` keeps
   growing: nothing prunes it. An incremental pass takes about 90 seconds on a 262k-transcript
   catalog even when little changed. `clyde doctor` looks only for the systemd units, so a launchd
   agent does not satisfy its timer check.
2. **Re-run `report collect` for any window whose artifact predates this behavior.** Older artifacts
   silently omitted archived sessions and carry no marker saying so, so a `report merge` mixing old
   and new artifacts understates by whatever the old one dropped. Re-collecting is cheap: it reads
   only the catalog and scans no JSONL.

## Design

`docs/design/2026-06-24-clyde-umbrella-cli.md` (and its implementation notes). The session catalog
and MCP layers predate the umbrella, and their design docs still carry this tool's pre-rename
name in their filenames: `docs/design/2026-06-21-session-knowledge-catalog.md` and
`docs/design/2026-06-22-klod-sessions-mcp.md`.

## CI

```
otto ci      # lint + bloat + check (clippy -D warnings, fmt) + test, across the whole workspace
```
