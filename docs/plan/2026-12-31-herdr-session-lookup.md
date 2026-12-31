# Planning Doc: Find and label clyde sessions by herdr workspace and tab

**Author:** Scott Idler
**Date:** 2026-12-31
**Status:** Implemented
**Review Passes Completed:** 5/5

## Summary

- `clyde session ls --herdr <name>` returns the sessions open in the herdr tab or workspace with that name.
- "Open" means herdr detects Claude running in a pane now, and that pane reports a session id.
- `clyde session ls` and `clyde session search` label every session that is open in herdr with its workspace and tab.
- clyde asks herdr at query time. No schema change, no reindex, no MCP change. Without herdr, clyde behaves as it does today.

## Problem Statement

### Background

- herdr is a terminal workspace manager: a server holds workspaces, each workspace holds tabs, each tab holds panes. Claude Code runs in a pane.
- The request came from a clyde user who runs every session in herdr and remembers a session by its tab: [Finding clyde sessions by herdr tab](https://marquee.internal.tatari.dev/p/~keegan/finding-clyde-sessions-by-herdr-tab/).
- `herdr api snapshot` prints the live state as one JSON document. A pane that runs Claude carries the session id.

### Problem

- clyde has no herdr support. To go from "the Clyde tab" to a session id, a user has to read the pane or run a `jq` join by hand.
- Tab names alone do not cover it. herdr labels an unnamed tab with a number, and some users name the workspace instead.

### Measured herdr state (2026-12-31, herdr 0.9.3, author's host)

| Fact | Value |
|---|---|
| Workspaces / tabs / panes | 46 / 46 / 46 |
| Distinct tab labels | 1 (every tab is `1`) |
| Workspace labels | custom: `Clyde`, `Marquee`, `Second Brain`, ... |
| Panes with a Claude session id | 10 |
| Of those, panes where `pane.agent` is `claude` | 9 |
| The other one | a `zsh` prompt (`herdr pane process-info`). herdr kept the old session id |
| Open session ids found in clyde's catalog | all 9 seen in the first snapshot (9,295 rows from `ls`) |
| Snapshot size | 44,354 bytes |
| Snapshot wall time | 3 ms |
| No server on the socket | exit 1, stdout empty, JSON on stderr with `error.code` = `server_not_running` |
| Snapshot with `HERDR_SOCKET_PATH` unset | works (herdr finds its default socket) |

### Goals

- G1: given a tab name, return the matching session or sessions. (Requester)
- G2: `search` output shows the tab, custom or default, for a session open in herdr. Terminal and piped. (Requester)
- G3: the same two things work for workspace names. (Added in design: every tab on the author's host is `1`)
- G4: `ls` shows the same label as `search`. (Added in design: sibling commands behave identically)
- G5: a `--herdr` match cannot be lost to `--limit`. (Requester)
- G6: with no herdr, or herdr not running, unflagged commands give today's output and no error. (Requester)

### Non-Goals

- Excluded: herdr data in MCP responses. `sessions_search` is capped at 60,000 characters (`SEARCH_RESPONSE_MAX_CHARS`), and extra fields push hits out.
- Excluded: herdr data in `session export`. That is a versioned contract.
- Excluded: starting, focusing or changing anything in herdr. clyde only reads.
- Parked: remembering the tab after it closes. It needs storage, a capture hook and a schema version bump. Revisit if users ask to find closed sessions by tab.
- Parked: `search --herdr` and `resume --herdr`. `ls --herdr` covers lookup by name. Revisit if someone needs a name plus search terms.
- Parked: named herdr sessions (separate servers) and remote machines. clyde sees the server that a plain `herdr api snapshot` reaches.

## Proposed Solution

### Overview

```
$ clyde session ls --herdr clyde
1add5f65-5f8e-4fbd-b322-65a6bc31187a  clyde:main  Clyde/1
  2026-12-31  42 Review herdr tab lookup proposal
```

- One new module in the `clyde` crate runs `herdr api snapshot` and builds a map: session id -> where it is open.
- `ls --herdr` turns the name into session ids, then passes them to `Db::list` as a filter.
- The printers take the map and add the label.

### Architecture

**`common/src/proc.rs`: `run_to_file`**

- `run_bounded` is unsafe here. It drains stdout only after the child exits, so output over the pipe buffer (about 64 KB) deadlocks until its 120 s timeout. The measured snapshot is already 44 KB.
- `run_with_payload` uses files, but it carries the 900 s `CLAUDE_TIMEOUT`.
- Add `run_to_file(label, cmd, timeout, spawn_err) -> Result<Output>`: stdin null, stdout and stderr to temp files, `wait_bounded` with the caller's timeout. `spawn_err` handles spawn failures only, so a temp-file failure never looks like a missing binary.
- `run_with_payload` keeps its signature and shares the output-file code with `run_to_file`, so there is one copy.

**`clyde/src/herdr.rs`: new module, tests in `clyde/src/herdr/tests.rs`**

- `HerdrLocation { workspace: String, tab: String }`, serialized as is.
- `HerdrIndex`: the parsed snapshot. Holds every tab and workspace label, and session id -> `Vec<HerdrLocation>`. A `Vec` because one session can be open in two panes. Exact duplicates collapse, and the order is the snapshot's pane order.
- `fn snapshot() -> Result<HerdrIndex, HerdrError>`: runs `herdr` from `PATH` with a 2 s timeout. herdr picks the socket.
- `HerdrError` has two kinds:
  - `Unavailable`: no `herdr` binary (`ErrorKind::NotFound` from the spawn itself), or exit 1 with `error.code == "server_not_running"` in the JSON on stderr.
  - `Failed`: anything else. Timeout, other exit code, unparseable JSON.
- Parse rules:
  - Read `result.snapshot`.
  - Join `panes[].tab_id` to `tabs[].tab_id`, and `panes[].workspace_id` to `workspaces[].workspace_id`.
  - Keep panes with `agent == "claude"`, `agent_session.agent == "claude"` and `agent_session.kind == "id"`. The first condition is what drops a pane whose Claude has exited.
  - A running Claude pane with no `agent_session` is skipped with a debug log. herdr has no id for it.
  - An empty `agent_session.value` is `Failed`.
  - A missing `tabs`, `panes` or `workspaces` list is `Failed`, never an empty index.
  - A Claude pane whose tab or workspace id has no match is `Failed`.
- `fn matching(&self, name: &str) -> Match`: case-insensitive, whole-label comparison against tab and workspace labels. Returns `NoSuchLabel`, or `Sessions(Vec<String>)`, which can be empty.

**`sessions/src/model.rs` and `sessions/src/db.rs`: `Filters.session_ids`**

- New field `session_ids: Option<Vec<String>>`. `None` means no filter.
- `append_filters` adds `AND s.session_id IN (?, ...)`. `Some(vec![])` adds `AND 0`, so an empty set matches nothing.
- The predicate runs in SQL before `LIMIT` (G5).
- `clyde/src/main.rs` and `sessions/src/mcp.rs` build `Filters` with every field named, so both need the new field. MCP passes `None`.

**`clyde/src/main.rs` and `clyde/src/resume.rs`: wiring**

- `cmd_ls` with `--herdr`: take the snapshot first, before the lazy reindex, so a bad name fails without waiting for a reindex. Reuse the same index for the labels.
- `ls --herdr` compares the matched ids with the returned rows. If rows are missing, it prints one stderr line: how many open sessions are not listed, and the possible causes (not in the catalog, archived, or removed by another filter or `--limit`).
- `ls --herdr` shows every location of a returned session, not only the one that matched.
- `cmd_ls` without `--herdr`, and `cmd_search`: query first. Take the snapshot only if there are rows to label.
- `print_hits` and `print_records` take a `&HerdrIndex`. `print_record_line` prints the label after the location, with control characters stripped.
- `resume::settle` prints the same listings when there is no TTY, and the README says they match `search` and `ls` exactly. It takes the snapshot too, so that stays true. The fzf picker is unchanged.
- `clyde session move` calls `resume::settle` as well, so its no-TTY candidate list gets the same labels. herdr data never affects which session is resumed or moved.
- The `Failed` warning goes to stderr with `eprintln!`. `warn!` reaches only the log file.
- `main.rs` is at 1,243 lines against a 1,500 limit. Label and JSON code goes in `herdr.rs`.

### Data Model

- No schema change. Nothing is stored.
- `SessionRecord` and `SearchHit` do not change, so MCP and export cannot pick up the new field.
- Piped JSON gains one optional key, `herdr`:
  - `ls`: on each array element.
  - `search`: on each `results[]` element, beside `record`.
  - A session that is not open in herdr has no `herdr` key.

```json
"herdr": [{ "workspace": "Clyde", "tab": "1" }]
```

- `herdr.rs` serializes the existing value to `serde_json::Value` and inserts the key. That avoids a second copy of `SearchResults` that could drift. Key order inside an object can change; the keys and values do not.
- With no labels to add, the printers use today's `print_json` path, so the output is byte-identical to today.
- `Db::search` applies its 60,000-character cap before the labels are added. Labeled CLI output can go slightly over. MCP cannot, because it never gets labels.

### API Design

| Command | herdr state | Result |
|---|---|---|
| `ls --herdr <name>` | name matches, sessions open | those sessions, exit 0 |
| `ls --herdr <name>` | name matches, no Claude session in it | `no sessions` or `[]`, exit 0 |
| `ls --herdr <name>` | name matches, some sessions not listed | the listed ones, plus the stderr count, exit 0 |
| `ls --herdr <name>` | no tab or workspace has that name | error naming the label, exit 1 |
| `ls --herdr <name>` | `Unavailable` or `Failed` | error with the cause, exit 1 |
| `ls`, `search` | running | labels on open sessions |
| `ls`, `search` | `Unavailable` | today's output, debug log only |
| `ls`, `search` | `Failed` | today's output, one warning line on stderr, exit 0 |

- `--herdr` combines with the other `ls` filters. All of them must match.
- Terminal label: `workspace/tab`. Several locations are joined with `, `.
- A default tab name matches like any other. `--herdr 1` can return many sessions.
- An open session that is not in the catalog does not appear, and the stderr count says so. The lazy reindex normally adds it first.

### Implementation Plan

#### Phase 1: Bounded file-backed subprocess helper and session id filter
**Model:** sonnet
- Add `run_to_file` in `common/src/proc.rs`. Move the shared output-file code out of `run_with_payload`.
- Add `Filters.session_ids` and its predicate in `append_filters`. Update both full `Filters` literals.
- Tests, `common/src/proc/tests.rs`, prefix `run_to_file_`:
  - 200 KB of stdout comes back whole.
  - a child that outlives the timeout is killed and returns an error.
- Tests, `sessions/src/db/tests.rs`, prefix `session_ids_`:
  - an old session in the set is returned with `limit: Some(1)` while newer sessions exist.
  - an empty set returns no rows.
  - the set combines with `repo`.
- **Success criteria:**
  - `cargo test -p common run_to_file` runs at least 2 tests, all pass.
    - Observed on main: `running 0 tests ... 322 filtered out` (built by this phase).
  - `cargo test -p sessions session_ids` runs at least 3 tests, all pass.
    - Observed on main: `running 0 tests ... 348 filtered out` (built by this phase).
  - Bite check: with the `session_ids` predicate removed from `append_filters`, `cargo test -p sessions session_ids` fails.
    - Observed on main: cannot run yet; Phase 1 builds the predicate and its tests.

#### Phase 2: herdr module, flag and labels
**Model:** opus
- Add `clyde/src/herdr.rs` as described above.
- Add `--herdr <NAME>` to `LsArgs`. The help text says it matches a tab or workspace name, and only sessions open now.
- Wire `cmd_ls`, `cmd_search`, `print_hits`, `print_records` and `resume::settle`.
- Unit tests, `clyde/src/herdr/tests.rs`, inline JSON fixtures with made-up names:
  - tab label match, workspace label match, case-insensitive match.
  - `1` does not match `10`.
  - two tabs with the same label return both sessions.
  - one session in two panes yields two locations.
  - ignored: a non-Claude pane, a pane with no `agent_session`, and a pane with a Claude session id whose `agent` is null.
  - an empty session id is `Failed`.
  - the terminal label is `workspace/tab`, joins two locations, and strips control characters placed in a tab name.
  - a missing `workspaces` list is `Failed`; `server_not_running` is `Unavailable`.
- Integration tests, `clyde/tests/herdr.rs`, with a fake `herdr` script first on `PATH` (the pattern in `clyde/tests/resume.rs`):
  - each row of the API Design table.
  - a custom tab name returns its session and not an unrelated one.
  - with herdr unavailable, `ls` and `search` stdout is byte-identical to a run with no `herdr` on `PATH`.
  - `ls` and `search` JSON carry `herdr` for the open session and omit the key for the other.
  - `resume` and `move` with several matches and no TTY print the same JSON as `search`.
- Put a fake `herdr` on `PATH` in `clyde/tests/search.rs`, `resume.rs` and `move.rs`, so no test reaches a live server.
- **Success criteria:**
  - `cargo test -p clyde herdr` runs at least 20 tests, all pass.
    - Observed on main: `running 0 tests` in every clyde test binary (built by this phase).
  - Bite check: with the `agent == "claude"` pane condition removed, `cargo test -p clyde herdr` fails.
    - Observed on main: cannot run yet; Phase 2 builds the condition and its test.
  - `cargo test -p clyde --test mcp_stdio` passes unchanged.
    - Observed on main: passes (inside `otto ci`, see AC6).

#### Phase 3: Docs
**Model:** sonnet
- `README.md`: `--herdr` and the label, with one example. State that it covers sessions open in herdr on this host, and that herdr must report session ids for Claude.
- `plugin/skills/sessions/SKILL.md`: add a CLI-only section for `clyde session ls --herdr <name>`, like the one for `move`. The skill sends agents to MCP first, and MCP has no herdr lookup.
- **Success criteria:**
  - `rg -c -- '--herdr' README.md plugin/skills/sessions/SKILL.md` lists both files.
    - Observed on main: no output, exit 1.

## Acceptance Criteria

AC1 to AC5 run on a host with herdr running, a workspace named `Clyde` with a Claude session in it, and this branch's `clyde` installed.

- [ ] AC1: these two commands print the same non-empty list:
  - `clyde session ls --herdr clyde | jq -r '.[]."session-id"' | sort -u`
    - Observed on main (430aece): `clyde session ls --herdr clyde | jq -r '.[]."session-id"' | sort -u` prints `unexpected argument '--herdr'` and no ids. Built by Phase 2.
  - `herdr api snapshot | jq -r '.result.snapshot as $s | ($s.workspaces|map({(.workspace_id):.label})|add) as $w | ($s.tabs|map({(.tab_id):.label})|add) as $t | $s.panes[] | select(.agent=="claude" and .agent_session.agent=="claude" and .agent_session.kind=="id") | select(($w[.workspace_id]|ascii_downcase)=="clyde" or ($t[.tab_id]|ascii_downcase)=="clyde") | .agent_session.value' | sort -u`
    - Observed on main (430aece): 1 id.
- [ ] AC2: these two commands print the same rows of id, workspace and tab. An open session that is archived or not in the catalog may be missing from the first.
  - `clyde session ls | jq -r '.[] | select(.herdr) | ."session-id" as $i | .herdr[] | [$i,.workspace,.tab] | @tsv' | sort -u`
    - Observed on main (430aece): 0 rows. Built by Phase 2.
  - `herdr api snapshot | jq -r '.result.snapshot as $s | ($s.workspaces|map({(.workspace_id):.label})|add) as $w | ($s.tabs|map({(.tab_id):.label})|add) as $t | $s.panes[] | select(.agent=="claude" and .agent_session.agent=="claude" and .agent_session.kind=="id") | [.agent_session.value, $w[.workspace_id], $t[.tab_id]] | @tsv' | sort -u`
    - Observed on main (430aece): 9 rows.
- [ ] AC3: `HERDR_SOCKET_PATH=/nonexistent/x.sock clyde session ls --limit 1 --no-reindex` prints one record, writes nothing to stderr and exits 0.
  - Observed on main (430aece): one record, 0 bytes on stderr. Must stay so.
- [ ] AC4: `HERDR_SOCKET_PATH=/nonexistent/x.sock clyde session ls --herdr clyde` exits 1 and stderr contains `no herdr server is running`.
  - Observed on main (430aece): exit 2, `unexpected argument`. Built by Phase 2.
- [ ] AC5: `clyde session search herdr clyde --sort recency | jq '[.results[]|select(.herdr)]|length'` returns at least `1` while a session about this work is open in herdr.
  - Observed on main (430aece): `0`. Built by Phase 2.
- [ ] AC6: `otto ci` exits 0 on the branch.
  - Observed on main (430aece): exit 0, `[ci] ✅ All CI checks passed!`.

## Resolved Decisions

- 2026-12-31, match workspace names too: on the author's host every tab is labelled `1` and the names are on the workspaces. A tab-only match would return every open session.
- 2026-12-31, one flag for both: the user knows a name, not which level it is on. The label in the output shows which one matched.
- 2026-12-31, whole-label match, not substring: default labels are numbers, and a substring `1` would also match `10` to `19`. This differs from `--repo` and `--model` on purpose.
- 2026-12-31, live lookup, no storage: 3 ms per call, no schema bump. The cost is that closed tabs cannot be found.
- 2026-12-31, explicit flag fails loudly, unflagged use does not: an empty result for `--herdr` would read as "no such session" when herdr was never asked.
- 2026-12-31, no MCP change (requester's open question): the response cap makes every extra field cost hits.
- 2026-12-31, panel round 1, "open" means running: a session id alone is not enough. One pane on the author's host held an id with only `zsh` in it. `pane.agent` separates the two.
- 2026-12-31, panel round 1, no kill switch for the unflagged lookup: it is a local read-only call at 3 ms, bounded at 2 s, and a failure prints a warning.
- 2026-12-31, panel round 1, no separate MCP or export leak test: the types they serialize do not change.
- 2026-12-31, panel round 1, warning kept on unflagged commands: missing labels with no reason given would look like "not open".
- 2026-12-31, panel round 1: all 3 must-fix and 9 cheap-win findings are folded in above. The other deferred items (peak-memory measurement, duplicate-id checks, a recovery procedure, release proof) add nothing after the byte-identical path and the gated PR flow.

## Alternatives Considered

### Store the workspace and tab in the catalog
- **Pros:** finds closed sessions by tab.
- **Cons:** needs a capture hook on every host, a schema bump, and a rule for renamed or reused tabs.
- **Why not chosen:** the request is about open tabs. Parked, with a revisit condition.

### Add the field to `SessionRecord` or `SearchHit`
- **Pros:** typed, no JSON insertion.
- **Cons:** both types are serialized to MCP clients, and the `sessions` crate would carry a field that only the CLI fills.
- **Why not chosen:** the boundary between catalog and terminal state would exist only by convention.

### Talk to the herdr socket directly
- **Pros:** no subprocess.
- **Cons:** clyde would own herdr's wire protocol and socket discovery.
- **Why not chosen:** the CLI already does both in 3 ms.

### Leave it to a `jq` one-liner
- **Pros:** no code.
- **Cons:** `search` output still has no label, and each user has to know the join.
- **Why not chosen:** it does not meet G2.

## Technical Considerations

### Dependencies
- No new crates. `herdr` is an optional runtime tool, so it does not go in the required tools list.

### Blast Radius
- `tatari-tv/clyde` only. No ship order.
- Scripts that read piped `ls` or `search` JSON see one new optional key.

### Performance
- One 3 ms subprocess per `ls` or `search` that has rows. Worst case is the 2 s timeout when herdr hangs.

### Security
- Workspace and tab names go to the terminal and to piped output on the same host. Nothing is stored or sent.
- Labels are user-set text. Terminal output strips control characters from them.

### Testing Strategy
- Unit tests for parsing and matching, integration tests with a fake `herdr`, live AC1 to AC5 after install. Custom tab names are proven by the integration test, because every tab on the author's host is `1`.
- Do not run uncapped `cargo mutants`. It has exhausted memory and killed herdr before (`docs/handoff/session-move-mutants-oom.md`).

### Rollout Plan
- clyde is gated: `bump release` on the branch, `/pr:create`, merge, `bump finish`.
- After install, run AC1 to AC5.

## Risks and Mitigations

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| herdr changes the snapshot shape | Med | Low | `Failed`: a warning without the flag, an error with it. Never an empty index |
| Snapshot outgrows the pipe buffer | High | High | `run_to_file` uses files, with a 200 KB test |
| herdr hangs | Low | Med | 2 s timeout, child killed and reaped |
| A test run on a herdr host reads live state | Med | Low | Every test file that runs `ls`, `search`, `resume` or `move` puts a fake `herdr` first on `PATH` |
| herdr fails to detect a running Claude | Low | Low | The session loses its label. `search` and `ls` still list it |

## Open Questions

## References
- [Finding clyde sessions by herdr tab](https://marquee.internal.tatari.dev/p/~keegan/finding-clyde-sessions-by-herdr-tab/) (the request)
- `docs/design/2026-10-24-clyde-session-resume-query-picker.md` (the no-TTY listing behavior)
- `docs/handoff/session-move-mutants-oom.md`
