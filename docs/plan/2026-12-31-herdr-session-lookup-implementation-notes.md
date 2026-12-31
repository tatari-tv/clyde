# Implementation notes: find and label clyde sessions by herdr workspace and tab

## Phase 1: Bounded file-backed subprocess helper and session id filter
### Design decisions
- Shared output-file code is one private type: `common/src/proc.rs:OutputFiles` (`attach`, `collect`), used by `run_to_file` and `run_with_payload`, so there is one copy.
- Temp files are created before the spawn: `common/src/proc.rs:run_to_file`, so `spawn_err` only ever sees a spawn failure.
- The predicate is its own function: `sessions/src/db.rs:append_session_ids_filter`, matching `append_repo_filter`. An empty set appends `AND 0`.
- No dead-code handling for `run_to_file`: it is a `pub` item of a library crate, so clippy with `-D warnings` passes with no caller until Phase 2. No `allow` and no placeholder caller.

### Deviations
- A third `run_to_file_` test beyond the two listed, for the spawn-failure path through `spawn_err`.
- The bite block makes the predicate unreachable (`if false`) instead of deleting the call: `sessions` has `#![deny(dead_code)]`, so deleting it fails the build and no test fails by assertion.
- The doc says to update both full `Filters` literals. `clyde/src/main.rs:cmd_ls` and `sessions/src/mcp.rs` were the two; every other site uses `..Default::default()`.

### Tradeoffs
- The timeout test proves the kill with a marker file the child would write after its sleep, vs asserting elapsed time: elapsed time passes even when the child is left running.
- `run_to_file`'s timeout message is generic, vs a caller-supplied message: the caller already passes `label`.

### Open questions
- None.

### Tests proven to fail

```bite
[
  {
    "break": "append_filters drops the session_ids predicate",
    "file": "sessions/src/db.rs",
    "old": "        append_session_ids_filter(sql, binds, ids);\n",
    "new": "        if false {\n            append_session_ids_filter(sql, binds, ids);\n        }\n",
    "run": "cargo test -p sessions --lib session_ids",
    "tests": [
      "session_ids_filter_applies_before_limit",
      "session_ids_empty_set_returns_no_rows",
      "session_ids_filter_combines_with_repo"
    ]
  },
  {
    "break": "child stdout goes to a pipe nobody drains while it runs",
    "file": "common/src/proc.rs",
    "old": "cmd.stdout(Stdio::from(stdout_handle))",
    "new": "drop(stdout_handle);\n        cmd.stdout(Stdio::piped())",
    "run": "cargo test -p common --lib run_to_file",
    "tests": ["run_to_file_returns_stdout_larger_than_the_pipe_buffer_whole"]
  },
  {
    "break": "run_to_file ignores the caller's timeout",
    "file": "common/src/proc.rs",
    "old": "let status = wait_bounded(&mut child, label, timeout, || {",
    "new": "let status = wait_bounded(&mut child, label, CLAUDE_TIMEOUT, || {",
    "run": "cargo test -p common --lib run_to_file",
    "tests": ["run_to_file_kills_a_child_that_outlives_the_timeout"]
  },
  {
    "break": "run_to_file skips the caller's spawn_err",
    "file": "common/src/proc.rs",
    "old": "let mut child = cmd.stdin(Stdio::null()).spawn().map_err(spawn_err)?;",
    "new": "drop(spawn_err);\n    let mut child = cmd.stdin(Stdio::null()).spawn()?;",
    "run": "cargo test -p common --lib run_to_file",
    "tests": ["run_to_file_maps_a_spawn_failure_through_the_callers_closure"]
  }
]
```
