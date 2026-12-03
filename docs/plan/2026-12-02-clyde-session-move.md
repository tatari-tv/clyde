# Design Document: clyde session move

**Author:** Scott Idler
**Date:** 2026-12-02
**Status:** Implemented
**Review Passes Completed:** 5/5 (panel round 1 folded in)

## Summary

Add `clyde session move <query>... --to <dir>`: relocate one Claude Code session so it lives under another project directory. The transcript, its `<id>/` sibling dir, the session's recorded primary `cwd`, its in-transcript self-references, and the clyde catalog row move together. One catalog commit is the single point of no return: before it, any failure leaves the source untouched; after it, the move has happened.

## Problem Statement

### Background

- Claude Code files every transcript under its launch directory: `<claude-dir>/projects/<enc(cwd)>/<id>.jsonl`, plus an optional `<id>/` holding `subagents/` and `tool-results/` (most sessions have no `<id>/`)
- `enc` replaces every non-alphanumeric UTF-16 code unit with `-`; past 200 chars it truncates and appends a base-36 hash (Claude Code 2.1.334 binary; 0 mismatches across 1,160 dirs on this machine)
- `clyde session resume` (`clyde/src/resume.rs`) chdirs to the catalog row's `cwd`, then execs `claude --resume <id>`
- Claude Code 2.1.330+ resolves `--resume <id>` by trying the cwd's project dir, then worktree dirs, then a scan of every project dir for a unique `<id>.jsonl`

### Problem

A session started in the wrong directory stays filed there. Request (a coworker, Slack DM, 2026-12-02): "move a session to another project directory."

- The `/resume` picker and `--continue` list only the cwd's project dir: the session is invisible from the dir it belongs to
- `clyde session resume` always lands in the old directory, because the catalog row carries the old `cwd`
- The scan fallback is a lookup, not a move: appends keep going to the old file (Phase 0 (a))

### Goals

- One command relocates a session to a target directory: files, recorded primary `cwd`, self-references, catalog row
- After a move, `claude --resume <id>` from the target finds the session in the target's own project dir, and `clyde session resume <id>` lands in the target
- Fail closed: every refusal happens before the commit point, with nothing changed

### Non-Goals

- **Excluded:** moving a session that is open in a running Claude Code process
- **Excluded:** rewriting other paths inside tool calls and tool output (2,360 repo-path hits in one sample transcript): that is history. The one exception is the session's own self-reference prefix (see Transcript rewrite rules), because those paths name files the move relocates
- **Excluded:** rewriting `cwd` values other than exact matches of the primary cwd: a session that cd'd into other repos keeps those
- **Excluded:** editing Claude Code's own state: `.config.json` `projects[...]` (trust, `lastSessionId`), `history.jsonl`, per-project `memory/`
- **Excluded:** an MCP move tool: the sessions MCP server is read-only by design (`sessions/src/mcp.rs`)
- **Excluded:** moving a session across the work/personal scope boundary
- **Parked:** bulk moves (`--all-from <dir>`). Revisit when single moves prove to be the bottleneck
- **Parked:** moving a staged-only (TTL-reaped) session. Revisit if asked; `claude --resume` cannot attach to it anyway

## Proposed Solution

### Overview

```
clyde session move <query>... --to <dir>
  -> lazy reindex; resolve <query> to exactly one session
  -> preflight (read-only): every refusal
  -> prepare: write rewritten copies under enc(target)
  -> re-check: live guard + source unchanged
  -> COMMIT: one catalog transaction (row + destination facts)       <- point of no return
  -> finish: remove source; refresh staged copy; verify row           (failures warn, exit 0)
```

### Architecture

| Piece | Crate / file | New or reused |
|---|---|---|
| `encode_dir(path)` project-dir encoder | `session/src/project.rs` | new |
| transcript rewrite + prepare/finish | `session/src/relocate.rs` | new |
| `publish_new(path, bytes, mtime)`: mtime set on temp, `persist_noclobber` | `common/src/atomic.rs` | new helper beside `write_atomic` |
| live-session guard over `<claude-dir>/sessions/*.json` | `clyde/src/relocate/live.rs` | new (`libc`, already a `clyde` dep) |
| destination facts, computed without writing | `sessions/src/index.rs` | new pure seam over the `apply_chain` steps |
| single-transaction catalog writer `Db::relocate` | `sessions/src/db.rs` | new |
| query resolution + picker | `clyde/src/resume.rs` `resolve_query`, `resume/pick.rs` | reused, lifted to `pub(crate)` |
| CLI verb + handler | `clyde/src/cli.rs` `SessionsCommand::Move`, `clyde/src/relocate.rs` | new |

### Data Model

No schema change. `Db::relocate(id, RelocateRow)` writes in ONE transaction:

- `cwd`, `project_dir`, `transcript_path`, `archived = 0`
- the destination facts computed in preflight: `repo`, `repo_source`, `repo_rank`, `repo_probe`, `repo_host`, `repo_host_slug`, REPLACED (not `upsert_repo`'s upgrade-only path, which would keep the old repo)
- Not `modified`: the move keeps the file mtime, so a later reindex returns `SkippedUnchanged` against a row that already points at the new path
- Not `scope`, `scope_override`, `enriched_modified`, tags, summary, efficiency: content is unchanged, and the preflight proved the scope is unchanged

The gate and the stored state use the same facts, so they cannot disagree.

### API Design

```
clyde session move [OPTIONS] --to <DIR> [QUERY]...

  QUERY         session id, unique prefix, or search terms; omit to pick
  --to DIR      target project directory; must exist; canonicalized
  --no-reindex  skip the lazy reindex (same as resume)
```

- `--to` is a flag, not a second positional: `QUERY` is variadic
- An argument that looks like an id (`looks_like_id`) must resolve to exactly one session. Unlike resume, no fallthrough to text search: a destructive verb never auto-picks by body text
- Success prints one line: `moved <id> <old-cwd> -> <new-cwd>`
- Exit codes:
  - `0`: moved, or already there; post-commit cleanup warnings go to stderr naming each leftover path
  - `1`: nothing moved (unresolved or ambiguous query without a TTY, a preflight refusal, a pre-commit I/O error); or the source grew after the commit (see Relocation order, step 6)
  - Not `2`: clap and `renew` own it for usage errors

### Transcript rewrite rules

Applied to the parent `<id>.jsonl` and every `<id>/subagents/*.jsonl`:

- **Primary cwd** = the row's `cwd` (the first top-level `cwd`, `session/src/parse.rs`)
- **Top-level `cwd`:** a line containing `"cwd"` is parsed as `BTreeMap<String, &RawValue>` (serde_json `raw_value` feature). If the top-level `cwd` value equals the primary cwd exactly, the bytes of that `RawValue` are replaced by the JSON-encoded target. The span comes from `RawValue::get()`, a subslice of the line; every other byte is copied unchanged
  - Proven 2026-12-02 against serde_json 1.0.150: `{"x":{"cwd":"/a"},"n":1.50,"cwd" : "/a","s":"é \/ \n"}` -> only the top-level `"/a"` became `"/b"`; nested cwd, float, escapes, and whitespace byte-identical
- **Not rewritten:** nested `cwd` (`...git_state.cwd`), and top-level cwds that differ from the primary cwd, including descendants. A session started in `$HOME` that cd'd into `$HOME/repos/x` must not get `B/repos/x`
- **Self-references:** the byte strings `<projects>/<old-enc>/<id>/` and `<projects>/<old-enc>/<id>.jsonl` become their `<new-enc>` forms anywhere on the line. They name files this move relocates (tool-results Claude Code may re-read), and the prefix carries the session id, so no other path can match
- **Malformed line** (any line containing `"cwd"` that fails to parse, including a truncated last line): refuse the whole move in preflight
- Byte-identity guarantee: every line is identical except at the primary-cwd spans and the self-reference strings

### Relocation order

1. **Preflight**, read-only. All refusals below happen here
2. **Prepare** (`relocate::prepare`): `create_dir_all(enc(target))`; for each jsonl, `publish_new` the rewritten bytes with the source mtime set on the temp file before `persist_noclobber`; copy every other file under `<id>/`. Record source size + mtime
3. **Re-check:** live guard again; source sizes and mtimes unchanged. On a change, or on any error in 2-3: remove what step 2 created, exit 1, source untouched
4. **Commit:** `Db::relocate`, one transaction. On failure: same rollback as step 3
5. **Finish** (`relocate::finish`): re-stat the source; if unchanged, remove the source jsonl and `<id>/`
6. If the source grew between steps 3 and 5 (a live writer won the race): keep both copies, exit 1, stderr names both paths and says the catalog now points at the target
7. If `staged_path` is set, force-copy the moved files over the staged copy. `copy_if_newer` would skip it, because the mtime is unchanged
8. Re-read the row; if a concurrent reindex wrote an old `cwd`, `project_dir`, or repo, re-apply `Db::relocate` once and warn

- Failures in 5, 7, 8 are warnings with the leftover named; the exit stays 0
- The projects root is the parent of the row's `project_dir`, never recomputed: `session::paths::claude_projects_dir()` ignores `CLAUDE_CONFIG_DIR`. `<claude-dir>` is that root's parent

### Preflight refusals

- `--to` is not an existing directory
- `CLAUDE_CODE_PROJECT_DIR_NAME` is set: Claude Code would not use `enc(target)`
- `<claude-dir>/sessions/` does not exist: the live guard cannot run
- the session is live: a `<claude-dir>/sessions/<pid>.json` names this `sessionId` and `kill(pid, 0)` succeeds or fails with `EPERM`. An unreadable or unparseable registry file is a refusal too
- the session has no live transcript (staged-only)
- the session has no recorded `cwd`
- a line containing `"cwd"` fails to parse
- `enc(target)/<id>.jsonl` or `enc(target)/<id>/` exists
- `enc(target)` equals the source project dir but the canonical target differs from the primary cwd (an encoding collision, such as `/tmp/a-b` vs `/tmp/a/b`). The same canonical cwd is not a refusal: exit 0, `already in <dir>`
- **cross-scope:**
  - compute the destination facts for the target, without writing
  - source scope = `classify_row` (`sessions/src/routing.rs`) on the row as stored, `scope_override` included
  - destination scope = `classify_row` on the destination facts, with no override
  - refuse if they differ, or if the destination cannot be classified

### Implementation Plan

#### Phase 0: Prove Claude Code's resume behavior around a move
**Model:** sonnet
- Operator spike, zero code, run on the author's yes: `claude -p` (calls the Anthropic API) in scratch dirs A and B under the scratchpad
- Approved by author: run the Phase 0 `claude -p` spike in scratchpad dirs (2026-12-02)
- Seed: in A, `claude -p "Remember the token <uuid>. Reply OK."`; record the session id
- (a) No move: `cd B && claude -p --resume <id> "What token did I give you?"`
- (b) Move `<id>.jsonl` to `enc(B)` and rewrite the primary cwd by hand; from B, ask again
- (c) B reached through a symlink: which encoded dir Claude Code creates
- Record the Claude Code version and the evidence in this doc
- **Success criteria:**
  - (a) and (b) answer with the token, keep the same session id, and leave exactly one `<id>.jsonl` across `projects/`
  - (b) grows only the copy under `enc(B)`
  - (c) names the encoded dir that was created
- **Reopens:** if (b) fails, the whole design is reopened. If (a) shows appends going to B, the Resolved Decision "build it" is reopened. If (c) shows the logical path, "canonicalize `--to`" is reopened
- **Results (2026-12-02, Claude Code 2.1.334, `CLAUDE_CONFIG_DIR` and `CLAUDE_CODE_PROJECT_DIR_NAME` unset), session `c8714923`:**
  - Seed in A: `OK`; `enc(A)/<id>.jsonl` 36 lines; no `<id>/` dir
  - (a) PASS, and "build it" stands: from B, same session id, token returned; `ls projects/*/<id>.jsonl` lists only `enc(A)`, which grew 36 -> 50; no `enc(B)` dir created. The 7 new lines with a top-level `cwd` record B, the 20 earlier ones A: a fallback resume files new turns under the old dir while recording the new cwd
  - (b) PASS: moved to `enc(B)` with the 20 exact-A `cwd` values rewritten and the mtime kept; from B, same session id, token returned; exactly one `<id>.jsonl` (under `enc(B)`), grew 50 -> 62; `enc(A)` empty
  - (c) PASS, and "canonicalize `--to`" stands: launched from symlink `L` (physical `B`), new session `2122b017` landed in `enc(B)` with `cwd` = `.../p0/B`; Claude Code encodes the physical path

#### Phase 1: Project-dir encoder
**Model:** sonnet
- `session/src/project.rs`: `pub fn encode_dir(path: &Path) -> String`, iterating `encode_utf16()`. The 200-char cut appends `abs(i32 31-hash)` in base 36, computed in i64
- Unit vectors: >=5 real dir names from this machine; 1 non-BMP char -> `--`; 2 over-200 paths with hashes computed from the JS formula
- `#[ignore]` corpus test `encode_dir_matches_local_corpus` over `~/.claude/projects`
- **Success criteria:** `cargo test -p session project` passes; the non-BMP vector yields `--`

#### Phase 2: Transcript rewrite, prepare, finish
**Model:** opus
- `common/src/atomic.rs` `publish_new`; `serde_json` `raw_value` feature in `session/Cargo.toml`
- `session/src/relocate.rs`: `rewrite_line`, `prepare(...) -> Prepared` (steps 2, plus step 3's rollback via `Prepared::abort`), `finish(...)` (steps 5-6)
- **Success criteria:**
  - Fixture: primary cwd twice, a descendant cwd, another repo's cwd, a nested `git_state.cwd`, a `\u`-escaped string, a tool-results self-reference. Afterwards: primary-cwd values rewritten; descendant, other-repo, and nested cwds byte-identical; 0 old self-references; all other bytes identical
  - Parent-only fixture (no `<id>/`) relocates
  - `Prepared::abort` after an injected failure leaves the source tree byte-identical and no destination files; a destination created after preflight is not overwritten

#### Phase 3: Destination facts, scope gate, catalog commit
**Model:** opus
- `sessions/src/index.rs`: pure `destination_facts(cwd, ...) -> DestFacts`, the same probe/host/resolver steps as `apply_chain`, with no writes
- `Db::relocate`: one transaction, row + `DestFacts` replaced
- scope gate on `classify_row`, as in Preflight refusals
- **Success criteria:**
  - Two unanchored git checkouts, one with a personal origin and one with an allowlisted work origin: refused
  - An unanchored dir with a work origin vs a work-anchored dir: allowed
  - After `Db::relocate`: `reconcile_archived` leaves the row unarchived; `scope_override` unchanged; a following `reindex` reports it skipped-unchanged; `repo` is the target's slug, even when the old repo had a better rank

#### Phase 4: CLI verb and guards
**Model:** sonnet
- `SessionsCommand::Move(MoveArgs)`; lift `Resolution`/`resolve_query` to `pub(crate)` with the no-fallthrough rule for id-shaped args; `clyde/src/relocate.rs` runs preflight -> prepare -> re-check -> commit -> finish -> staged refresh -> verify
- `clyde/tests/move.rs` on the `clyde/tests/resume.rs` fixture (tempdir `projects/` and `sessions/`, stub `claude`, `--db`)
- **Success criteria:**
  - A move followed by `clyde session resume <id> --no-reindex` makes the stub print `cwd=<target>`
  - A `<tmp>/sessions/<pid>.json` naming the test's own pid exits 1 with the source tree and catalog row unchanged
  - An id prefix matching two sessions exits 1 without searching

#### Phase 5: Docs
**Model:** sonnet
- README `## Command surface`: add `move`, plus the already-missing `export` and `scope`; add a `## Moving sessions` section
- `plugin/skills/sessions/SKILL.md`: `move` is CLI-only; the MCP stays read-only
- Shakedown: move a throwaway session, resume it from the target, and confirm the `/resume` picker lists it there (the stub `claude` and `claude -p` cannot check the picker)
- **Success criteria:** `rg -c 'session move' README.md plugin/skills/sessions/SKILL.md` >= 1 each; `otto ci` exits 0

## Acceptance Criteria

- [ ] `clyde session move --help` prints usage naming `--to`
  - Observed on main: (2026-12-02) `clyde session move --help` -> `error: unrecognized subcommand 'move'`. `--to` is built in Phase 4
- [ ] `cargo test -p session encode_dir_matches_local_corpus -- --ignored` reports `1 passed` (0 mismatches). `ok` alone is not enough: an unknown filter also prints `ok`
  - Observed on main: (2026-12-02) `test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 102 filtered out` (test built in Phase 1). Baseline for the rule, from a one-off script over `~/.claude/projects`: `corpus: match=1160 mismatch=0`
- [ ] After a move in the Phase 4 fixture, the source project dir holds no `<id>.jsonl` and no `<id>/`, and the target holds both
  - Observed on main: (2026-12-02) cannot run yet; `clyde/tests/move.rs` is built in Phase 4
- [ ] A refused move (live, occupied, cross-scope) exits 1, and the move itself changes neither the source tree nor the catalog row, verified with `--no-reindex`. The verb runs the lazy reindex before preflight, the same as resume (API Design), and that reindex may refresh the row from disk independent of the move, so only `--no-reindex` isolates what the move wrote
  - Observed on main: (2026-12-02) cannot run yet; the preflight is built in Phases 3-4
- [ ] `otto ci` exits 0
  - Observed on main: (2026-12-02, `a5d7544`) `exit=0`, `[ci] ✅ All CI checks passed!`

## Resolved Decisions

- **2026-12-02: build it despite Claude Code's scan fallback.** The fallback finds the session but leaves it filed under the old dir. The picker and `--continue` from the target still miss it, and clyde's resume still lands in the old cwd. Phase 0 (a) confirmed: appends stay under `enc(A)`
- **2026-12-02: keep the mtime and write the row directly** (both panel seats agree). Bumping the mtime re-offers the row to enrichment (`modified > enriched_modified`) and invalidates efficiency
- **2026-12-02: scope gate is `classify_row` on both sides, not anchor equality** (panel round 1, both seats). `ScopePolicy::scope_of` returns an `Anchor`, and anchor equality both refuses valid moves and admits personal->work moves between unanchored checkouts
- **2026-12-02: `scope_override` counts on the source side only.** It is the operator's word on what this session is. The destination is classified fresh, so an override can never carry a session into the other scope
- **2026-12-02: the `Db::relocate` commit is the single point of no return** (panel round 1, both seats). Roll back before it; warn and keep the target after it
- **2026-12-02: rewrite exact primary-cwd matches only** (panel round 1). A descendant rule mis-rewrites `$HOME`-started sessions into paths that never existed
- **2026-12-02: the cwd span splice uses `BTreeMap<String, &RawValue>`.** `Map<String, Box<RawValue>>` does not compile on serde_json 1.0.150 (panel round 1). The borrowed form compiles and gives a byte-exact span (proof under Transcript rewrite rules)
- **2026-12-02: self-references are a stated exception to the history non-goal.** They name files the move relocates, so leaving them dangling breaks the session
- **2026-12-02: encoding collisions refuse.** Rewriting cwd in place within one bucket is a second code path for a case nobody has hit
- **2026-12-02: id-shaped queries never fall through to text search** (panel defer item, adopted because it is cheap and the verb is destructive)
- **2026-12-02: canonicalize `--to`.** Claude Code encodes the physical path (Phase 0 (c))
- **2026-12-02: `--to` flag, not a second positional,** because `QUERY` is variadic

## Alternatives Considered

### Alternative 1: Document `cd <target> && claude --resume <id>`
- **Description:** rely on the 2.1.330+ scan fallback; no clyde change
- **Pros:** zero code
- **Cons:** the session stays filed under the old dir; the picker and `--continue` still miss it; clyde's resume still lands in the old cwd
- **Why not chosen:** it does not do what was asked

### Alternative 2: Plain `mv` then `clyde session reindex`
- **Description:** move the files with the shell and let reindex catch up
- **Pros:** no new write path
- **Cons:** `mv` keeps the mtime, so `upsert_session` (`sessions/src/db.rs`) skips the row, `reconcile_archived` marks it archived, and `cwd` still points at the old dir
- **Why not chosen:** it silently corrupts the catalog

### Alternative 3: Reserialize every line through `serde_json::Value`
- **Description:** parse and re-emit the whole transcript
- **Pros:** simplest code
- **Cons:** key order rests on a transitive feature; floats and escapes may not round-trip; it touches lines with no cwd
- **Why not chosen:** a move must not alter content it does not mean to

### Alternative 4: Anchor-equality scope gate (`ScopePolicy::scope_of`)
- **Description:** compare the cwd anchors of source and target
- **Pros:** cheap, no git probe
- **Cons:** an `Anchor` is not a scope; it admits personal->work between unanchored checkouts
- **Why not chosen:** it fails open on the exact leak the gate exists to stop

## Technical Considerations

### Dependencies

- No new crates. `session` gains the `serde_json` `raw_value` feature
- Claude Code's on-disk layout (encoding, `<id>/` sibling, `sessions/<pid>.json`, `CLAUDE_CODE_PROJECT_DIR_NAME`) is an external contract read from 2.1.334; Phase 0 records the version

### Blast Radius

- This repo only. Nothing besides clyde reads clyde's catalog for `cwd`
- Writes outside the repo at runtime: the operator's own `<claude-dir>/projects/` and `sessions.db`
- Ship order: a single PR, gated release (`bump --gates`: classic protection + workflows)

### Performance

- One session per call: one read and one write of each transcript, and one destination probe (one `git` call)

### Security

- No secrets touched. The `classify_row` scope gate is the control. It keeps a move from turning a personal session into enrichment input for the work account

### Testing Strategy

- Unit: encoder vectors and rewrite/prepare/abort/finish (Phases 1-2)
- Db: `Db::open_memory()` fixtures for the scope gate and `Db::relocate` (Phase 3)
- Integration: `clyde/tests/move.rs` with a stub `claude` (Phase 4)
- Corpus: `encode_dir` over every local project dir (acceptance)
- Shakedown: picker discovery from the target (Phase 5)

### Rollout Plan

- `bump release` on the branch, `/pr:create` with `Release: rides this PR`, `bump finish` after merge, then the Phase 5 shakedown

## Risks and Mitigations

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| Claude Code changes its dir encoding | Low | High | Encoder vectors from real dirs; the corpus check fails loudly |
| A live writer appends to the source mid-move | Low | High | Preflight live guard; re-check before commit; re-stat before removal keeps both copies and exits 1. Residual, accepted: the re-stat in `finish` and the unlink are not atomic, so an append landing between them is lost. Claude Code exposes no writer lock to coordinate with; the live guard and the pre-commit re-check narrow the window but do not close it |
| pid reuse makes a dead session look live | Low | Low | The refusal names the pid file; the operator deletes the stale file |
| A reindex running during the move writes the old cwd's repo back (`index.rs` reads rows before it probes) or flips `archived` | Low | Med | Step 8 re-reads the row and re-applies `Db::relocate` once; `archived` self-heals on the next reindex because the target exists |
| The rewrite alters unrelated bytes | Low | High | `&RawValue` span splice; byte-identity assertions in Phase 2 |
| Crash between commit and source removal | Low | Med | The catalog already points at the target; the leftover source is named; Claude Code's scan finds two copies and resumes neither until one is removed |

## Open Questions

None.

## References

- Research brief and panel round 1 synthesis (`~/.cache/review-panel/runs/99e4fe71/synthesis.md`), this session
- Prior art: `docs/design/2026-10-24-clyde-session-resume-query-picker.md`
- `clyde/src/resume.rs`, `sessions/src/db.rs`, `sessions/src/index.rs`, `sessions/src/routing.rs`, `session/src/parse.rs`, `session/src/scope.rs`, `session/src/stage.rs`, `common/src/atomic.rs`
