# report

Scans Claude Code session JSONL files and emits a per-host JSON report, plus a synthesized
markdown writeup. A member crate of the [`clyde`](../README.md) umbrella workspace.

- Umbrella: `clyde report <collect|render|merge>`

Library API: `report::{ReportArgs, ReportCli, run}`. See the top-level README and
`docs/design/2026-06-24-clyde-umbrella-cli.md` for the umbrella architecture.

## What the dollar figures mean

Every rendered artifact carries this disclosure verbatim, next to the total-spend figure it
qualifies:

> Total spend is modeled Claude Code catalog spend at published list rates; account-level billed
> spend comes from Claude Enterprise Analytics.

Every dollar amount this crate emits is **modeled**, not billed. It is token counts multiplied by
Anthropic's published per-token list rates, sourced from clyde's own pricing feed at
<https://tatari-tv.github.io/clyde/> (embedded baseline as the fallback; see `pricing/CLAUDE.md`).
Rates and the cache multipliers it applies (1.25x for a 5m cache write, 2x for 1h, 0.1x for a read)
come from <https://platform.claude.com/docs/en/about-claude/pricing.md>.

**Tatari is on Claude Enterprise, and the authoritative spend figure is the Claude Enterprise
Analytics cost report**, not this crate. Pull the PER-USER one with the `anthropic-usage-report`
skill (`pull-usage-report.py --report user-cost --start <since> --end <until>`); it needs an
owner-created Analytics key with `read:analytics` scope, which clyde itself never holds.

So when a report says `$9,450.31`, read it as "this much token consumption, priced at list." Two
figures can legitimately differ from it:

- **The Analytics cost report for the same person** is the real number. It covers everything that
  account was billed across every Claude product, including claude.ai web, Cowork and other clients
  and hosts, so `billed >= modeled` is the expected relationship and a positive difference means
  usage clyde cannot see, not a miscount.
- **Per-model spend inside a report** is re-priced from the fetched feed, while the catalog's
  `efficiency_json` stores costs at the **embedded** baseline on purpose, so a persisted value stays
  reproducible on a later reindex regardless of network state (`efficiency/src/metrics.rs`).

`report render --reconcile <analytics-export.json>` does the comparison for you and prints billed,
modeled and `unseen-account-spend` in the artifact:

```bash
python3 ~/.claude/skills/anthropic-usage-report/pull-usage-report.py \
  --report user-cost --start 2026-06-26T00:00:00Z --end 2026-07-25T00:00:00Z
clyde report render --reconcile enterprise-user-cost-2026-06-26-2026-07-25.json
```

Three things that surprise people:

- **The export must be `--report user-cost`, not `--report cost`.** `clyde report` reads one user's
  sessions on one machine, so the only billed figure it can honestly set beside its own total is
  that same user's. The org-wide export is rejected by name: it bills every seat in the
  organization, so setting it beside one operator's modeled total publishes the rest of the
  company's Claude usage as spend clyde failed to account for -- on a real window that dwarfed the
  operator's own figure by more than an order of magnitude. Scoped to the operator, the same window
  reconciles to partial coverage with an explainable remainder.
- **The operator is the persona's work email** (`persona whoami`), the same identity the report's
  persona block carries. Override it with `--reconcile-user <email>`. An export with no row for that
  person is a hard error: never a silent `$0.00` billed, never a fallback to the org total.
- **The window is checked, and a `user-cost` export does not state its own.** The per-user endpoints
  return `starting_at`/`ending_at` as null, so the period is read from the filename
  `pull-usage-report.py` writes (`enterprise-user-cost-<start>-<end>.json`) and compared against the
  report's `--since`/`--until`. Rename the file and the render fails rather than compare two
  possibly different periods.

Amounts on the Analytics cost endpoints are decimal-string **cents** (`"41280.000000"` is `$412.80`);
`reconcile` divides by 100 exactly once. `billed` reads the export's `amount` (what the account was
actually billed), not `list_amount`.

## Render output formats

`report render` turns a collected JSON report into one of five output formats, selected with
`--format` (case-insensitive). Rust authors every number, table and chart; the LLM fills a small
fixed set of prose slots. Two document shapes: Markdown (`markdown`, `pdf`, `marquee-markdown`) and
a self-contained HTML dashboard (`html`, `marquee-html`). Pandoc is only ever invoked for `pdf`.

| `--format`         | what it does                                                             | `-o`     | pandoc |
|--------------------|---------------------------------------------------------------------------|----------|--------|
| `markdown` (default) | writes Markdown to `-o <path>`, to stdout (`-o -`), or to `./<YYYY-MM>-claude-report.md` | yes | no |
| `pdf`              | converts the Markdown to PDF via pandoc (`--pdf-engine`, default `weasyprint`; `apt install weasyprint`) | yes | **yes** |
| `html`             | writes one self-contained HTML page (inline CSS, JS and SVG; no external requests) to `-o <path>`, to stdout (`-o -`), or to `./<YYYY-MM>-claude-report.html` | yes | no |
| `marquee-markdown` | publishes the Markdown as `index.md` to [marquee](https://github.com/tatari-tv/marquee); marquee applies its house style | rejected | no |
| `marquee-html`     | publishes the same page as `index.html`; marquee serves it as written | rejected | no |

### Why clyde writes HTML now

This reverses the old rule that clyde has no HTML format and no HTML authorship
(`docs/design/2026-07-29-render-inversion.md`). That rule existed because the 2026-07 HTML path
had the model write the markup. Render inversion changed who authors the page: Rust now writes
every number and every chart, and the model only fills the prose slots. A Rust-owned HTML template
adds no model-authored surface. Slot text is escaped and sanitized, and a test fails the build if
a figure on the page is not one the binary computed. See
`docs/design/2026-10-10-report-html-dashboard.md`.

Render knobs live under `render:` in `clyde.yml` (see `clyde.yml.example`): `format`,
`table-top-n` (rows shown before a table folds), `waste.heavy-models` and
`waste.short-session-turns` (the rules behind the "Unobserved and Flagged Spend" section).

### Skill and MCP call columns

The "By skill" and "By MCP tool" tables carry call columns next to spend, and each has a calls/spend
chart above it:

- **Calls**: how many times the skill or MCP tool was invoked
- **Sessions**: sessions that touched the key
- **$/call**: spend divided by calls, over the sessions that counted calls only
- **Time** and **Avg** (MCP only): wall time and mean time per timed call
- MCP keys read `server / tool`. A key with no server segment shows server `_unknown`
- `†` marks a partial row: some session spent on that key without counting calls (a catalog row
  from before call counting). Calls, Time and $/call show `n/a` when none of the row's sessions counted
- The chart carries the same `†` on a partial row's call count. An `n/a` row is left off the chart
- Under `--no-rollup`, a subagent that inherited its parent's skill tag shows that skill's tokens with
  0 calls. A caption says so
- Coverage line under both tables: "Calls counted on N of M sessions". It prints only when N < M
- When no session counted calls, the call columns are omitted. No wall of `n/a`

What is not counted:

- Skill time. A skill's work runs through the normal turn loop, so there is no clean span to time
- Built-in slash commands (`/model`, `/clear`, and the like). A slash command counts as a skill call
  in one of two ways:
  - Confirmed: the next record loads a skill (`Base directory for this skill:`)
  - Unconfirmed: no skill loads, but the session group spends under that skill name. So `/simplify`
    counts, `/model` does not
- MCP calls with no result or no timestamp are counted but not timed

Fork dedupe. A forked subagent copies its source's history inline, so the same message shows up in
more than one file. Within a session group:

- Usage is taken once per `message.id`, group-wide, as the field-wise max across copies
- Outcomes are summed, and each result is counted once by `tool_use_id`
- Efficiency signals (tool errors, interrupts, compactions, turn durations) are counted once per
  `tool_use_id` or record `uuid`
- Skill and MCP calls are counted once per tool_use `id`

### Agent-type calls

The "Agent-Type Cost Attribution" table reads `Agent Type | Calls | Sessions | Tokens | Spend | $/call`,
with a calls/spend chart above it in the HTML page:

- **Calls**: how many subagents of that type ran. An agent call is a subagent recorded in the
  session with tokens. A resumed agent (SendMessage, a teammate continuation) counts once, because it
  keeps one `agentId`. A fork is an ordinary type with its own row
- **Sessions**: sessions that held a subagent of that type
- **$/call**: the type's spend divided by its calls
- Failed spawns are not calls. An `Agent` tool_use that errored never ran and carries no spend
- A subagent with no tokens is not a call and makes no row, the same rule the Spend column uses
- A teammate runs as its own top-level session, not as a subagent of the spawner. Its spend sits under
  that session's `(main-session)` row, and it adds no call
- `(main-session)` is the spend that no subagent accounts for. It shows `n/a` for Calls and $/call,
  because it is not a spawn, and it is left off the chart
- Under `--no-rollup` each subagent is its own row, so a type's Sessions equals its Calls

Cost per skill and per MCP tool moved with it, so figures from an older binary will not match.

### After upgrading: reindex, then re-collect

The report JSON is schema v4 (v3's per-day per-model buckets, plus skill and MCP call counts). An
older report is rejected by `render` and `merge` with a message naming the schema. On each host:

```bash
clyde session reindex    # backfills per-day buckets into the catalog; check recomputed / kept / unrecoverable
clyde report collect ... # write a fresh v4 report
```

`reindex` keeps stored accounting for any session whose transcript bytes are gone (`kept`); it
never overwrites real numbers with a partial recompute.

`pdf` requires `pandoc` on `PATH`; the marquee formats require the `marquee` CLI with an
authenticated session.

An LLM transport is **optional**. With none available the data sections render in full and the prose
slots come out empty, with a WARN on stderr -- a render cannot fail whole-artifact. When it IS
present it needs no credential at all, shelling out to the locally installed `claude` CLI and using
the Claude Code login you already have (see [LLM transport](#llm-transport) below).

## LLM transport

The prose slots and the `report eval` judge go through the one LLM transport clyde has: it shells
out to the local `claude` CLI in headless print mode, using the Claude Code login you already have.
clyde never reads, stores, refreshes, or transmits a credential: the `claude` binary owns auth end to
end, the same way `marquee` owns its own Okta tokens.

Configure the model pins and the output ceilings in `clyde.yml`:

```yaml
# ~/.config/clyde/clyde.yml
render:
  model: claude-opus-4-8           # model pin for the prose slots and the eval judge
  slot-max-output-tokens: 1500     # output ceiling for ONE prose slot
  judge-max-output-tokens: 32000   # output ceiling for the eval judge
```

Precedence is the house convention: flag > config > default.

One `model` pin covers both jobs. The key is deliberately not named `markdown-model`: that name
belonged to the whole-document authoring job, which no longer exists.

The slot ceiling is small on purpose. A slot is a few sentences of digit-free prose, so 1500 leaves
generous headroom while still catching a model that starts writing a whole document instead.

The ceiling cannot be put on the wire as a hard cap: the transport instead compares the reported
`usage.output_tokens` against it after the fact. The artifact is therefore complete when it is
refused, and the tokens are already billed -- so raise the key the error names rather than
re-running. `0` is rejected at config load.

### Two things to know before you rely on it

**There is no fallback if `claude` is missing or broken.** Resolving `claude` on PATH is a presence
check, never a success check. If the CLI is present but fails -- logged out, stale install, rate
limited, plan cap -- the render **fails loudly** naming the install-and-login remedy. There is no
second transport to fall back to and none is silently picked, so a broken login surfaces immediately
instead of hiding behind a billing switch.

**The transport bills your Claude Code plan.** Renders draw on your personal plan's rate limits, so
several parallel renders can hit a per-user limit. There is no service-credential path to route
around that.

```bash
clyde report render                              # Markdown (default)
clyde report render --format pdf -o report.pdf
url=$(clyde report render --format marquee-markdown --space eng)   # prints the published URL
```

- `marquee-markdown` prints the published **URL to stdout** (the status line goes to stderr), so
  `url=$(clyde report render --format marquee-markdown)` captures it. Use `--space <space>` to
  target a marquee space other than your personal one.
- `-o`/`--output` is rejected with `marquee-markdown`: the output is a URL, not a file.
- **marquee auth:** render probes `marquee whoami`. If you are not logged in *and* you are on an
  interactive terminal, it runs `marquee login` once, then retries. In a non-TTY context (SSH
  without a tty, CI, an agent) it does **not** launch the interactive flow: it errors and tells
  you to run `marquee login` yourself, so a headless render can never hang on a login prompt.

## Default format via `clyde.yml`

The default `--format` (used when the flag is omitted) can be set in
`$XDG_CONFIG_HOME/clyde/clyde.yml`. Precedence is the usual **CLI flag > config > built-in**
(`markdown`):

```yaml
# ~/.config/clyde/clyde.yml
render:
  format: marquee-markdown   # markdown | pdf | marquee-markdown
```

With the above, a bare `clyde report render` publishes to marquee, while `--format markdown` still
overrides back to a local Markdown file for a single run. An absent file (or absent `render:`
section) leaves the default at `markdown`.

## Measuring render quality: `clyde report eval`

The same report JSON renders differently every month by design, so narrative quality is measured on
frozen fixtures rather than eyeballed. There are two layers, split by what they cost.

**Mechanical** checks are deterministic, offline and free, so they run in `otto ci` against the
committed golden artifacts under `fixtures/report/`: every cited repo, date and quoted phrase must
exist in the context, the required sections must be present and the forbidden ones absent, Hard
prohibition 2's phrase list and the em-dash must be absent, the foreign-number guard must be clean,
and every digit-bearing chart attribute must be one the binary computed.

**Judged** scoring costs tokens and needs a network, so it runs from `otto eval` before a release,
never in CI. A model scores a FRESH render 0 to 3 on citation accuracy, coverage of the top three
`by-repo` rows and the top agent type, prohibition compliance, and readability; a score below the
floor committed in that fixture's `eval.yml` exits non-zero.

```bash
otto eval                                              # the three committed fixtures, judged
clyde report eval --fixture fixtures/report/local      # a real month, locally, never committed
clyde report eval --write-goldens                      # regenerate the committed goldens
```

Every committed fixture is **synthesized** by a seeded generator (`cargo run -p report --bin
fixtures`), never derived from real session data: this repo is public, and session titles and enrich
summaries are the sensitive payload. Real-data evaluation reads `fixtures/report/local/`, which is
gitignored. See `fixtures/report/README.md` for the layout and the regeneration flow.
