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
