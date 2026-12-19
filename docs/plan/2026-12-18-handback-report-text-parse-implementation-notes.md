## Phase 1: Shared user-text helper in the parse
### Design decisions
- `user_text` / `UserText` / `strip_handback_frame` in `session/src/parse.rs`: one helper feeds both user arms (`ingest_file_messages`, `Acc::ingest_line`) so export/grep/read and the stored body cannot drift.
- Peer text bypasses `is_command_noise` and `extract_command_name`; empty peer text is dropped (still counted in `n_msgs`, which increments first).
- Frame strip works on `origin.body` lines: the frame must be line 1, or line 2 after a leading line; the report is the remaining lines with one two-space indent stripped each, joined by `\n`.
- Tests build JSON with `serde_json::json!` so wrapped `message.content` and `origin` stay readable; names prefixed `handback_` / `peer_`.
### Deviations
- The doc says the frame is accepted on line 2 "after a `SECURITY WARNING:` line"; the implementation accepts line 2 after any first line (the first line is never inspected). Same effect on every measured record, simpler.
- Extra tests beyond the doc's bullets: peer with no usable origin string (content fallback, still peer) and empty peer text dropped but counted.
### Tradeoffs
- `lines()` then `join("\n")` normalizes CRLF and drops a trailing newline vs. preserving bytes: the text is trimmed downstream anyway.
### Open questions
- None. `PARSE_VERSION` deliberately not bumped (Phase 2).

## Phase 2: PARSE_VERSION 3 backfill for stored search rows

Written by the orchestrator after the implementation audit: the Phase 2 worker reported this section appended, but it was not in commit 4e23423.

### Design decisions
- Body search rebuild inline in the `Backfilled` arm (`sessions/src/index.rs`) through the new `Db::rebuild_body_fts_of` (`sessions/src/db/activity.rs`): `sessions_body_fts` has no trigger, so no suppression is needed and no body is carried in `ParseDerivedWrite`.
- `first_prompt` is not capped again in `index.rs`; the parse's `MAX_FIRST_PROMPT_CHARS` is the one cap.
- The `modified` guard binds `to_rfc3339()`, the same format `upsert_session` stores.

### Deviations
- When the `modified` guard skips a row, its `sessions_fts` title update is skipped too (`set_parse_derived_many`). Not in the doc; without it search would show a title the column never got.

### Tradeoffs
- The mid-write rollback test injects failure with a test-only `RAISE(ABORT)` trigger rather than a fault hook in production code: the failure is a real SQLite error inside the production transaction.

### Open questions
- None.

## Implementation audit (panel round 2): folded in

### Design decisions
- C1 (`strip_handback_frame`, `session/src/parse.rs`): the frame is accepted on line 2 only after a line 1 that `trim_start()`s to `SECURITY WARNING:`. Supersedes the Phase 1 entry that accepted line 2 after any line 1. Tests: `handback_old_indented_security_warning_line_is_dropped`, `handback_old_frame_after_other_content_keeps_the_raw_body` (fails on the Phase 1 code).
- C2 (`rebuild_body_fts_of`, `set_parse_derived_many`): archived rows keep their body search row and `first_prompt` (`AND archived = 0`, and a `CASE` on `first_prompt`). Title and version still move, as under v2. Test: `parse_derived_backfill_leaves_archived_first_prompt_and_body_alone` (fails without the change). Affects 0 rows on the live and rehearsal catalogs; it closes the gap with G3.
- C4: the search assert in `parse_derived_backfill_cleans_first_prompt_and_body_search_without_moving_the_cursor` now uses `complete`, a token only the report holds; `terraform` also matched the title.
- C5: planning doc Performance and Blast Radius corrected (chunk of up to 256 parsed sessions; enrichment listed as a consumer).

### Deviations
- None.

### Tradeoffs
- C4, second half, pushed back: `parse_derived_second_reindex_writes_nothing` already asserts `skipped_unchanged == 1` and `backfilled == 0`, so the `Backfilled` arm, the only caller of the rebuild, is never entered. An identical-content rewrite cannot happen there.
- D1, D2 from the audit (deferred in the synthesis) stay deferred: no new behavior.

### Open questions
- None.
