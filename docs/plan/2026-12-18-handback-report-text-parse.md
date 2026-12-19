# Planning Doc: Use the subagent's report, not the hand-back wrapper, in clyde's parse

**Author:** Scott Idler
**Date:** 2026-12-18
**Status:** Implemented
**Review Passes Completed:** 5/5

## Summary

- clyde's parse stores a subagent hand-back as user text taken from `message.content`. That field wraps the report in harness boilerplate ("Another Claude session sent a message:" plus a "permission laundering" trailer).
- The fix reads the clean text from the transcript's `origin` object for peer records. It also keeps peer records out of `first_prompt`, and adds a `PARSE_VERSION` 3 backfill so stored search rows get clean too.
- No role change, no export schema change, no borg change.

## Problem Statement

### Background

- Borg's nightly harvest (`sb borg harvest`) distills dormant sessions into vault notes. It reads `clyde session export --id <id> --with-body`.
- Two paths in `session/src/parse.rs` read user text:
  - `parse_messages` / `parse_messages_bounded` (`ingest_file_messages`): live parse for `export --with-body` (`resolve_body` in `sessions/src/db/query.rs`), `session_grep` and `session_read`.
  - `parse_sessions` (`Acc::ingest_line`): `first_prompt`, title, and the body stored in the `sessions_body_fts` search index at reindex.
- Source handoff: `docs/handoff/handback-report-text-parse.md`.

### Problem

- 91 of 2,380 harvested lessons (2026-09-18 to 2026-12-18) restate the hand-back wrapper. It is the most repeated "lesson" in the vault.
- Root cause, verified:
  - Both user arms read only `message.content` through `extract_text`: `ingest_file_messages` (export/grep/read) and `Acc::ingest_line` (stored body, `first_prompt`).
  - The wrapper prefix is not in `NOISE_PREFIXES`, so every hand-back reaches the body, grep/read, the export and, when it is the first non-noise user record, `first_prompt`.
  - No parse code reads `isMeta` or `origin` today (`rg 'isMeta|origin|handback' session/src` finds nothing).
- A prefix-based noise filter is wrong: it would drop the report, which is the useful content.

### Measured record shapes (2026-12-18, ripr, `~/.claude/projects`)

Top-level `type:"user"` records carrying an `origin` object:

| origin.kind | handback | handbackReportText | `message.content` | count |
|---|---|---|---|---|
| peer | true | present | wrapper + report + trailer | 2,125 |
| peer | true | absent (pre 2.1.299) | same | 910 |
| peer | absent | n/a | wrapper + message + trailer | 9 |
| coordinator | n/a | n/a | "The coordinator sent a message..." | 149 |
| task-notification (`isMeta`) | n/a | n/a | `[SYSTEM NOTIFICATION - NOT USER INPUT]` | 509 |
| task-notification | n/a | n/a | `<task-notification>` (already noise) | 3,774 |
| human | n/a | n/a | the prompt | 12,913 |

- `handbackReportText` appears from Claude Code 2.1.299 on. Every hand-back from 2.1.278 to 2.1.296 lacks it.
- `origin.body` on a hand-back = one frame line (`[Subagent hand-back] ... The report follows:`) + the report indented two spaces. No outer wrapper, no trailer.
- Frame stripped + two-space indent removed from `origin.body` == `handbackReportText` in **2,122 of 2,122** records that carry both.
- On the 9 non-hand-back peer records, `origin.body` is the clean message.
- 437 files (420 sessions) match `rg -l '"handback":true'`. That count includes `attachment` records; the Staff Engineer seat counts 410 files / 394 sessions with a top-level peer record.
- The 2,122/2,122 figure covers records whose `origin.body` starts with the frame line. Exceptions seen: 3 pre-2.1.299 records put a `SECURITY WARNING: auto mode blocked this subagent's report` line before the frame (e.g. session `c4a6e354`, line 623).
- Some wrapped records carry no `origin` at all (e.g. session `76791f03`, line 134: content starts `Another Claude session sent a message:` then `<teammate-message`). This change leaves them as today.

### Goals

- G1: body, `session_grep`, `session_read` and `export --with-body` carry the report text and none of the wrapper, for new and pre-2.1.299 hand-backs. (Handoff "The fix".)
- G2: a peer record never sets `first_prompt`, so it never sets a title or a harvest exclude match. (Handoff open question 2.)
- G3: for live (non-archived) sessions, the stored search index and `first_prompt` get clean on the next reindex, without this change moving the export cursor. Archived rows are not re-parsed by reindex and keep their current values; wrapped records with no `origin` keep theirs too. (Required by G1: the handoff assumed search gets the fix "at once", but the body search index is stored, not live-parsed.)
- G4: no harvest re-publish caused by this change alone. (Handoff open question 1.)

### Non-Goals

- Excluded: borg-side string stripping. Borg never sees `origin`.
- Excluded: re-harvesting or cleaning the existing 91 vault claims. Separate decision.
- Excluded: re-enriching the 85 enrich-ok sessions whose summary may carry wrapper text. Enrichment only re-runs on its own triggers.
- Excluded: archived rows (40 with a wrapped `first_prompt`). Reindex never re-parses them; reaching them means re-parsing staged transcripts, which nobody asked for.
- Excluded: wrapped records with no `origin` object (teammate messages). No structured clean text exists for them.
- Excluded: a new role label. `Role::User` stays (see Resolved Decisions).
- Parked: coordinator messages (149) and `isMeta` system notifications (509). Not requested. Revisit if either shows up in harvested lessons.

## Proposed Solution

### Overview

One helper in `session/src/parse.rs` decides a user record's text. Both user arms call it, so the two paths cannot drift. The parse-derived backfill gains `first_prompt` and the body search rebuild.

### Architecture

- `session/src/parse.rs`
  - New `fn user_text(v: &Value) -> UserText`, where `UserText { text: String, peer: bool }`.
  - Rules, in order:
    1. `origin.kind == "peer"` and `origin.handback == true`:
       - `origin.handbackReportText` if it is a string.
       - else derive from `origin.body`: find the first line that starts with `[Subagent hand-back]` within the first two lines (line 1, or line 2 after a `SECURITY WARNING:` line). Drop it and every line above it, then strip one leading two-space indent from each remaining line.
       - else `origin.body` raw when no frame line is found.
    2. `origin.kind == "peer"`, no hand-back: `origin.body` if it is a string.
    3. A peer record with no usable `origin` string falls back to `extract_text(message.content)`, still `peer: true`.
    4. Anything else: `extract_text(message.content)`, `peer: false`. Byte-identical to today.
  - Peer text skips `is_command_noise` and `extract_command_name`: a report that happens to start with `<command-name>` or a noise prefix is still a report. A peer record whose text trims to empty is dropped.
  - `ingest_file_messages` user arm: text from `user_text`; noise filter applies to non-peer text only.
  - `Acc::ingest_line` user arm: text from `user_text`; `n_msgs += 1` stays first; `command_name` and `first_prompt` are set only when `!peer`; `append_body` for every non-empty peer text and every non-noise non-peer text.
  - With peer records skipped, `first_prompt` can come from a later record, including a subagent-file user record (7 of 72 cases the Staff seat modelled). Intended: that is the same rule that already applies when a parent file holds only noise.
  - `PARSE_VERSION` 2 -> 3, with a doc comment on why (same style as the v2 note).
- `session/src/model.rs`: the `Message` doc comment names `user_text` as the shared text source.
- `sessions/src/index.rs`, `Backfilled` arm (inside the existing reindex batch transaction):
  - Rebuild the body search row right away with `rebuild_body_fts(id, &parsed.body)`. `sessions_body_fts` carries no revision trigger, so this needs no trigger suppression, and no body is held past its own iteration.
  - Push a `ParseDerivedWrite` that now also carries `first_prompt` (capped at 2,000 chars) and `modified`.
- `sessions/src/db/activity.rs`: `ParseDerivedWrite` gains `first_prompt: Option<String>` and `modified`. `set_parse_derived_many` writes `first_prompt` in the same trigger-suppressed `UPDATE`, guarded by `AND modified = ?`. A row whose transcript changed after the batch commit is left for the content path; the guard only narrows the existing title race.
- Crash between the batch commit and the deferred write: the body search row is new, `parse_version` is still 2, so the next reindex redoes both. Idempotent.

### Data Model

- No schema change. No export schema change: body entries stay `{role, text, subagent}`.
- `parse_version` column moves to 3 on reindex, for every live row. Archived rows keep their version.

### API Design

- No CLI or MCP surface change.

### Implementation Plan

#### Phase 1: Shared user-text helper in the parse
**Model:** sonnet
- Add `user_text` and `UserText` in `session/src/parse.rs` per the rules above. Wire both user arms through it.
- Skip `first_prompt` for `peer` records.
- Update the `Message` doc comment in `session/src/model.rs`.
- Tests in `session/src/parse/tests.rs`, names prefixed `handback_` or `peer_`, pattern of `parse_messages_excludes_noise_and_labels_roles`:
  - new hand-back (with `handbackReportText`): `parse_sessions` body and `parse_messages` text hold the report; none hold `Another Claude session`, `permission laundering` or `[Subagent hand-back]`.
  - old hand-back (no `handbackReportText`): same asserts, text derived from `origin.body`, multi-line report with indented lines.
  - old hand-back with a `SECURITY WARNING:` line before the frame: text is the report only, no warning, no frame.
  - old hand-back whose `origin.body` lacks the frame line: text is `origin.body` raw.
  - hand-back whose report starts with `<command-name>`: kept in the body, does not set `command_name`.
  - non-hand-back peer: text is `origin.body`.
  - slash-command opener then a hand-back: `first_prompt` is `None`; `n_msgs` counts both.
  - plain human record: text and `first_prompt` unchanged.
- **Success criteria:**
  - `cargo test -p session handback` and `cargo test -p session peer` pass, with at least 5 tests run in total.
    - Observed on main: both `running 0 tests ... 144 filtered out` (built by this phase).
  - Bite check: with only the `parse.rs` change reverted (`git stash push session/src/parse.rs`), `cargo test -p session handback` fails.
    - Observed on main: cannot run yet; needs this phase's change and tests to exist.
  - Existing `cargo test -p session` tests pass unchanged.
    - Observed on main: 143 passed, 1 ignored (inside `otto ci` exit 0).

#### Phase 2: PARSE_VERSION 3 backfill for stored search rows
**Model:** opus
- Bump `PARSE_VERSION` to 3 with its doc comment.
- Rebuild the body search row inline in the `Backfilled` arm of `sessions/src/index.rs`.
- Extend `ParseDerivedWrite` and `set_parse_derived_many` with `first_prompt` and the `modified` guard.
- Tests in `sessions/src/db/tests/activity.rs`, beside `the_backfill_re_derives_the_title_and_keeps_fts_in_step`, names prefixed `parse_derived_`:
  - a `Backfilled` row gets the new `first_prompt` and body search text; the row's `updated_at` and the global `export_meta.revision` both stay flat.
  - a second reindex writes nothing.
  - a deferred write whose `modified` no longer matches the row updates nothing.
  - a `set_parse_derived_many` call that fails mid-write rolls back, and the revision trigger exists afterwards.
- **Success criteria:**
  - `cargo test -p sessions parse_derived` runs at least 4 tests, all pass.
    - Observed on main: `running 0 tests ... 1 filtered out` (built by this phase).
  - The existing `the_backfill_leaves_efficiency_and_the_export_cursor_untouched` still passes.
    - Observed on main: passes (inside `otto ci` exit 0).
  - `otto ci` exits 0.
    - Observed on main: exit 0.

## Acceptance Criteria

AC2-AC4 and AC7-AC8 need the release after Phase 2 installed on ripr plus a `clyde session reindex`. The observed values below are the baselines on main that they must change from.

- [ ] AC1: `cargo test -p session handback` runs at least 3 tests, all pass.
- [ ] AC2: `clyde session export --id c51a4e70 --with-body --no-reindex | jq '[.sessions[0].body[].text | select(test("Another Claude session|permission laundering"))] | length'` returns `0`.
- [ ] AC3: `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions where archived=0 and first_prompt like 'Another Claude session%'"` returns at most `8` (the live records with no `origin`, per the Staff seat's split of 72 fixable / 8 no-origin; a new teammate-message session since 2026-12-18 can add to it).
- [ ] AC4: `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions_body_fts where rowid=(select id from sessions where session_id like 'c51a4e70%') and body like '%Another Claude session sent a message:%'"` returns `0`.
- [ ] AC5: `otto ci` exits 0 on the branch.
- [ ] AC6: `cargo test -p sessions parse_derived` runs at least 4 tests, all pass.
- [ ] AC7: `clyde session export --id c51a4e70 --with-body --no-reindex | jq '[.sessions[0].body[].text | select(contains("Phase 0 of 8 is NOT complete"))] | length'` returns `1` (the report survives).
- [ ] AC8: `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions_body_fts where rowid=(select id from sessions where session_id like 'c51a4e70%') and sessions_body_fts match '\"Phase 0 of 8 is NOT complete\"'"` returns `1` (search still finds the report).

**Observed on main** (2026-12-18, ripr, main at 9dac7ad):

- AC1 `cargo test -p session handback` -> `running 0 tests ... 144 filtered out`. Built by Phase 1.
- AC2 `clyde session export --id c51a4e70 --with-body --no-reindex | jq '[.sessions[0].body[].text | select(test("Another Claude session|permission laundering"))] | length'` -> `10`. Export parses live, so it turns green on install.
- AC3 `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions where archived=0 and first_prompt like 'Another Claude session%'"` -> `81` (plus 40 archived, excluded). Needs the Phase 2 backfill + reindex.
- AC4 `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions_body_fts where rowid=(select id from sessions where session_id like 'c51a4e70%') and body like '%Another Claude session sent a message:%'"` -> `1`. Needs the Phase 2 backfill + reindex.
- AC5 `otto ci` -> exit 0, `[ci] ✅ All CI checks passed!`.
- AC6 `cargo test -p sessions parse_derived` -> `running 0 tests ... 1 filtered out`. Built by Phase 2.
- AC7 `clyde session export --id c51a4e70 --with-body --no-reindex | jq '[.sessions[0].body[].text | select(contains("Phase 0 of 8 is NOT complete"))] | length'` -> `1` (inside the wrapper today). Must stay `1`.
- AC8 `sqlite3 -readonly ~/.local/share/clyde/sessions.db "select count(*) from sessions_body_fts where rowid=(select id from sessions where session_id like 'c51a4e70%') and sessions_body_fts match '\"Phase 0 of 8 is NOT complete\"'"` -> `1`. Must stay `1`.
- Context, not a criterion: `clyde session reindex` is the step that applies the backfill on ripr.

## Resolved Decisions

- 2026-12-18, harvest re-publish (handoff Q1), revised after panel round 1: this change alone causes no new publish in practice. The guard is harvest's `n_msgs` filter, not cursor isolation.
  - The v3 backfill does not move the cursor: its `sessions` UPDATE runs under `without_revision_trigger`, and `sessions_body_fts` has no trigger. Phase 2 tests assert `export_meta.revision` stays flat.
  - The rollout's `clyde session reindex` DOES move `updated_at` on dormant live sessions, for a reason that predates this change: `cmd_reindex` runs `stage_dormant`, and `set_staged_path` is an unconditional `UPDATE` that fires the revision trigger. So sessions re-enter the export regardless.
  - On re-entry, harvest skips a thread whose total message count, keyed by its primary session, is unchanged (`borg/src/harvest/watermark.rs`, the `current_total_msgs != entry.n_msgs` check). This change leaves `n_msgs` alone (`n_msgs += 1` runs before any text is read).
  - Thread membership can shift if a changed `first_prompt` changes a title or an exclude-pattern match. The Staff seat modelled the current catalog before and after and got identical harvest decisions.
  - The body-hash `FollowUp` decision is in `watermark.rs` (body hash compare), with note identity in `identity.rs`. A thread whose `n_msgs` grew but whose new records add no body text gets a `FollowUp` instead of `Skip`. Accepted: rare, and the note carries clean text.
  - `--force` fetches a fresh body and gets clean text. Replay (`borg/src/replay.rs`) re-distills the staged `body.txt`, which keeps the wrapper. Accepted: replay reproduces a past run by design.
- 2026-12-18, `first_prompt` (Q2): peer records never set it. A hand-back is not a human prompt. 72 of 420 hand-back parent files currently take their `first_prompt` from one.
- 2026-12-18, role (Q3): keep `Role::User`. A new role string changes the export contract vocabulary, forces an `EXPORT_SCHEMA_VERSION` bump, and borg refuses unlisted versions. Cross-repo cost, no requested benefit.
- 2026-12-18, other kinds (Q4): non-hand-back peers use `origin.body` (same mechanism, no content string matching). Coordinator and system notifications parked.
- 2026-12-18, pre-2.1.299 records: derive from `origin.body` (frame line + indent strip), proven equal on 2,122/2,122. Raw `origin.body` when the frame is missing. The frame match runs on `origin.body`, a field written by the harness for this purpose, not on wrapped content.
- 2026-12-18, backfill: in scope for live rows. Without it the stored search index keeps the wrapper and 81 live `first_prompt`s stay wrapped until each transcript changes.
- 2026-12-18, backfill memory (panel M1, both seats): the body search row is rebuilt inline per session inside the reindex batch, not carried in `ParseDerivedWrite`. The deferred write carries only `first_prompt` (capped at 2,000 chars). No body is held past its own iteration.
- 2026-12-18, deferred-write race (panel D1): `set_parse_derived_many` guards on `modified`. Cheap, and fail-closed.
- 2026-12-18, partial reads and rollback (panel D2, D3): not new. The content path already writes a parsed body on a partial read, and a v2 binary leaves v3 bodies in place. Forward-fix only, as with v2.
- 2026-12-18, panel round 1 folded in: M1-M5, C1-C4, D1-D4 all dispositioned above or in Architecture, Testing and Rollout.

## Alternatives Considered

### Add the wrapper prefix to `NOISE_PREFIXES`
- **Pros:** one line.
- **Cons:** drops the report with the wrapper.
- **Why not chosen:** the report is the useful content.

### Strip the wrapper by string match on `message.content`
- **Pros:** works on every version.
- **Cons:** string surgery on a format with a variable trailer, `SECURITY WARNING` and `<artifact-content-authored-by-others/>` variants.
- **Why not chosen:** `origin` carries the clean text as data.

### Strip in borg
- **Why not chosen:** borg never sees `origin`; it would be a text-match workaround in the wrong repo.

### Parse-version bump without extending the backfill
- **Why not chosen:** the backfill writes only `activity_at` and `title`, so stored search and `first_prompt` stay dirty.

## Technical Considerations

### Dependencies
- None new.

### Blast Radius
- Code: `tatari-tv/clyde` only.
- Consumers that change behavior on install: borg harvest (export), `sessions_search`, `session_grep`, `session_read`, and enrichment (`parse_one` body, on its next run for a session). All get cleaner text; no contract change, so no ship order.

### Performance
- One extra `Value::get` chain per user record.
- The v3 backfill rewrites `first_prompt` and the body search entry once for every live row (3,968 live v2 rows on ripr; 3,246 archived v2 rows are not reached), then self-drains.
- Memory: the parsed sessions of one reindex chunk (up to 256, as before this change), plus up to 3,968 deferred `first_prompt`s of at most 2,000 chars each. No body is carried past its chunk.

### Security
- The hand-back frame line in `origin.body` says the report is model output, not user input. Dropping it from the stored body is fine: the body is search and harvest input, not an instruction channel. The role stays `user`, same as today.

### Testing Strategy
- Unit fixtures per record shape (Phase 1), db backfill tests (Phase 2), bite check, live AC2-AC4 after install.

### Rollout Plan
- `/plan:release`: clyde is gated (`bump --gates`: classic protection + workflows), so `bump release` on the branch, `/pr:create`, merge, `bump finish`.
- Then on ripr: run `clyde session reindex` by hand before the next scheduled harvest. Reason: the first v3 pass is long, and a lazy reindex from `export` could hit borg's 120 s subprocess timeout (panel D4).
- Then run AC2-AC4 and AC7-AC8.

## Risks and Mitigations

| Risk | Likelihood | Impact | Mitigation |
|------|------------|--------|------------|
| A future Claude Code changes `origin` shape | Med | Low | Missing fields fall back to today's `extract_text(content)` |
| Frame line wording changes in a future version | Low | Low | Only used when `handbackReportText` is absent (pre-2.1.299 records) |
| Backfill moves the export cursor and triggers mass harvest re-runs | Low | High | Same `without_revision_trigger` path as v2; Phase 2 test asserts `export_meta.revision` stays flat |
| Body search rebuild fails mid-batch | Low | Low | It runs inside the reindex batch transaction, so the whole batch rolls back |
| Deferred write fails mid-way | Low | High | Phase 2 test injects the failure and asserts rollback and that the revision trigger is restored |

## Open Questions

## References
- `docs/handoff/handback-report-text-parse.md`
- `docs/design/2026-07-17-session-export-contract.md`
- `~/repos/scottidler/second-brain/borg/src/harvest/identity.rs`, `watermark.rs`, `select.rs`
