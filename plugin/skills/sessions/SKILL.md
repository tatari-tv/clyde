---
name: sessions
description: Find, read, and analyze PAST Claude Code sessions - locate one by topic/repo/date/content ("what did we decide about X last week", "find the session where we debugged Y"), pull its transcript into context, or surface efficiency/behavior signals (cache reuse, tool-error rate, turn duration, worst cache-wasters). Use whenever a task needs a prior session's contents or its efficiency profile. (For spend/token totals use the cost skill.) Reads route through search/ls then export; it does NOT relaunch a session (that's a separate, explicit "reopen it" request).
user-invocable: true
argument-hint: "<search terms | session-id>"
---

# clyde:sessions

Locate a past Claude Code session and pull its contents into the current
context. clyde catalogs every session's transcript and metadata into a local
`sessions.db`.

## Prefer the MCP tools; fall back to the CLI

If clyde's session-catalog MCP server is registered, use its 6 tools directly:
`sessions_search` (ranked full-text search, one snippet per hit),
`sessions_ls` (filter by repo/date/tag/model), `session_open` (resolve an id or
unique prefix), `session_grep` (plain substring search within one session,
role-labeled excerpts with context), `session_read` (paged role-labeled
transcript messages), `session_efficiency` (cache-reuse / token / cost /
turn-duration signals). They return content directly, no shell needed.

If the MCP server is NOT registered, use the CLI as below.

## Reading a past session (the read path)

Two steps: **find the candidate, then read its body.**

```bash
clyde session search "retry backoff design"      # full-text, ranked; returns session ids + snippets
clyde session ls --repo owner/repo --since 7d    # narrow by repo/date/tag/model
```

Once you have the session id, read its transcript into context with `export`:

```bash
clyde session export --id <id> --with-body                    # one session's full record + parsed body
clyde session export --id <id> --with-body --max-body-bytes 200000   # cap the body (message-boundary safe)
```

- `--id` accepts a unique prefix, not just the full id.
- `--with-body` is what actually returns the transcript; without it you get
  metadata only.
- `--max-body-bytes` caps a large transcript at a message boundary (never
  mid-message) - use it when a session is huge and you only need a slice.

## `resume` is NOT a read path

`clyde session resume <id>` does **not** return content. Per its own definition
it resolves the session's recorded working directory, changes into it, and
**replaces the clyde process with `claude --resume <id>` (fork/exec)** - it
launches a fresh interactive Claude Code session and hands you the prompt.

- "Read / summarize / what did we decide in that session" -> `export --id
  --with-body` (or the MCP `session_read`). This is almost always what's wanted.
- "Reopen / continue that session interactively" -> `resume`, and only on an
  explicit request to reopen. To forward flags to `claude`, separate with `--`:
  `clyde session resume <id> -- --model opus`.

`resume` also takes search terms (`clyde session resume <query...>`): a single
unique id or id prefix resolves directly, anything else runs a search. One hit
resumes it, several open an fzf picker, and several with no TTY print the hits
and exit 1. With no query it opens the picker over the most recent sessions.
**An agent never calls `resume` with free text or no query**: with no TTY,
several hits exit 1, and one hit execs an interactive `claude` that takes over
the terminal. Find the id with `search` or `sessions_search`, then act on it.

These are two different jobs. Never route a "read this session" request through
`resume`.

## `move` is CLI-only

`clyde session move <id> --to <dir>` relocates a session to another project
directory. It is a mutating verb, so it exists only on the CLI: the MCP server
stays read-only and has no move tool. Run it only on an explicit request to
move a session, and pass the session id: search terms never select a session
for a move, and without a TTY they print the candidates and exit 1. Every
refusal (live session, occupied destination, cross work/personal scope, a
target whose scope is still provisional) exits 1 with nothing moved.

## herdr lookup is CLI-only

`clyde session ls --herdr <name>` lists the sessions open right now in the herdr
tab or workspace called `<name>` ("the session in my Clyde tab"). The MCP tools
have no herdr lookup and their results carry no tab, so use the CLI for this even
when the server is registered.

```bash
clyde session ls --herdr clyde    # ids of the sessions open under that name
```

- Matches a whole tab or workspace name, ignoring case. A name like `1` (an
  unnamed tab) can return many sessions.
- Covers only sessions open in herdr on this host, and only where herdr reports a
  session id for Claude. A closed tab is not found: use `search` or `ls`.
- Exit 1 means no tab or workspace has that name, or herdr could not be asked.
  An empty list means the name exists with no listed session in it: check stderr
  for a count of open sessions left out.
- Piped `ls` and `search` JSON carry a `herdr` array of `{workspace, tab}` on
  each open session. In `search` it sits on the `results[]` element, beside
  `record`.

Once you have the id, read it with `export` or `session_read` as above.

## Session efficiency signals

`clyde efficiency` mines the JSONL logs for cache reuse, tokens/cost, compaction,
turn duration, interrupts, and tool-error rate. (The MCP `session_efficiency`
tool returns the same signals when the server is registered.)

```bash
clyde efficiency                  # aggregate across sessions (default)
clyde efficiency session <id>     # per-session drill-down
clyde efficiency daily            # daily rollup (mirrors `cost daily`)
clyde efficiency weekly           # weekly rollup
clyde efficiency --worst 10       # rank the 10 worst sessions by cache-waste (lowest cache-read-share first)
```

- `--worst N` only takes effect without a subcommand; `--json` forces JSON on a
  TTY (it's already the default when piped).
