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

## Phase 2: herdr module, flag and labels
### Design decisions
- Two entry points, one per failure policy: `clyde/src/herdr.rs:find` for `--herdr`, where every way of not knowing is an error, and `labels_for` for unflagged listings, which never fails. The callers in `main.rs` and `resume.rs` stay one line each.
- The JSON insertion is one generic function: `clyde/src/herdr.rs:HerdrIndex::labeled`, used by `labeled_records` and `labeled_hits`. `None` means no listed session is open, and the printer then takes the old `print_json` path.
- The "no herdr server is running" text is herdr's own message, passed through by `read_output`, so it also names the socket.
- A failure cause has its control characters replaced by spaces (`HerdrError::failed`), because it can quote herdr's stderr and the warning must stay one line.
- The test stub is `clyde/tests/common/mod.rs:stub_herdr`, shared by `herdr.rs`, `search.rs`, `resume.rs` and `move.rs`. In `herdr.rs` and `search.rs` the stub directory is the whole `PATH`, so a live herdr cannot be reached even if the stub is missing. No other test file runs `ls`, `search`, `resume` or `move`.

### Deviations
- The doc's test list says the terminal label "drops an escape sequence". The code strips control characters, which is what the Architecture and Security sections say. For `ESC[2J` the ESC goes and `[2J` stays as plain text, which a terminal cannot act on.
- The unlisted-sessions line also names `--limit` as a cause. The doc lists three causes, but `--limit 1` on a name with two open sessions drops one as well.
- Extra tests beyond the list: the 2 s timeout, no herdr call when there are no rows, the order of name check and reindex, the terminal output, and the no-query `resume` list.

### Tradeoffs
- `agent_session.agent`, `kind` and `value` are required strings, vs optional ones: a renamed field in a new herdr is then a visible `Failed`, not a silently empty index.
- Unflagged commands ask herdr after the query, vs always asking first: no herdr process when there is nothing to label.

### Open questions
- None.

### Tests proven to fail

```bite
[
  {
    "break": "a pane whose Claude has exited still counts as open",
    "file": "clyde/src/herdr.rs",
    "old": "if pane.agent.as_deref() != Some(CLAUDE) {",
    "new": "if pane.agent.as_deref() == Some(\"no-such-agent\") {",
    "run": "cargo test -p clyde herdr",
    "tests": [
      "pane_whose_claude_has_exited_is_ignored"
    ]
  },
  {
    "break": "clyde looks for another agent's panes",
    "file": "clyde/src/herdr.rs",
    "old": "const CLAUDE: &str = \"claude\";",
    "new": "const CLAUDE: &str = \"codex\";",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "pane_running_another_agent_is_ignored"
    ]
  },
  {
    "break": "the agent of agent_session is not checked",
    "file": "clyde/src/herdr.rs",
    "old": "session.agent != CLAUDE || ",
    "new": "",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_with_another_agents_session_is_ignored"
    ]
  },
  {
    "break": "agent_session.kind path is read as a session id",
    "file": "clyde/src/herdr.rs",
    "old": "const SESSION_ID_KIND: &str = \"id\";",
    "new": "const SESSION_ID_KIND: &str = \"path\";",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_session_that_is_not_an_id_is_ignored"
    ]
  },
  {
    "break": "a Claude pane with no agent_session is an error",
    "file": "clyde/src/herdr.rs",
    "old": "            pane.pane_id\n        );\n        return Ok(None);",
    "new": "            pane.pane_id\n        );\n        return Err(HerdrError::failed(\"no session id\"));",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_without_an_agent_session_is_ignored"
    ]
  },
  {
    "break": "an empty session id is accepted",
    "file": "clyde/src/herdr.rs",
    "old": "if session.value.is_empty() {",
    "new": "if false {",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "empty_session_id_is_failed"
    ]
  },
  {
    "break": "a Claude pane with an unknown tab or workspace is skipped",
    "file": "clyde/src/herdr.rs",
    "old": ") else {\n                return Err(",
    "new": ") else {\n                if true {\n                    continue;\n                }\n                return Err(",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_with_an_unknown_tab_or_workspace_is_failed"
    ]
  },
  {
    "break": "a missing list reads as empty",
    "file": "clyde/src/herdr.rs",
    "old": "    workspaces: Vec<Workspace>,\n    tabs: Vec<Tab>,\n    panes: Vec<Pane>,",
    "new": "    #[serde(default)]\n    workspaces: Vec<Workspace>,\n    #[serde(default)]\n    tabs: Vec<Tab>,\n    #[serde(default)]\n    panes: Vec<Pane>,",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "a_missing_list_is_failed"
    ]
  },
  {
    "break": "matching is case-sensitive",
    "file": "clyde/src/herdr.rs",
    "old": "let name = name.to_lowercase();\n        let is_match = |label: &str| label.to_lowercase() == name;",
    "new": "let is_match = |label: &str| label == name;",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_ignoring_case",
      "herdr_flag_with_a_custom_tab_name_lists_only_its_session"
    ]
  },
  {
    "break": "matching is by substring",
    "file": "clyde/src/herdr.rs",
    "old": "label.to_lowercase() == name;",
    "new": "label.to_lowercase().contains(&name);",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "matches_the_whole_label_only"
    ]
  },
  {
    "break": "an unknown name matches no sessions instead of failing",
    "file": "clyde/src/herdr.rs",
    "old": "if !self.labels.iter()",
    "new": "if false && !self.labels.iter()",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "unknown_name_is_no_such_label",
      "herdr_flag_with_an_unknown_name_fails_and_names_it"
    ]
  },
  {
    "break": "only labels with an open session are known",
    "file": "clyde/src/herdr.rs",
    "old": "workspaces\n            .values()\n            .chain(tabs.values())\n            .map(|l| l.to_string())\n            .collect();",
    "new": "sessions.values().flatten().flat_map(|l| [l.workspace.clone(), l.tab.clone()]).collect();",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "label_with_no_claude_session_matches_no_sessions",
      "herdr_flag_with_no_claude_session_in_the_match_lists_nothing"
    ]
  },
  {
    "break": "tab labels are not matched",
    "file": "clyde/src/herdr.rs",
    "old": " || is_match(&l.tab)",
    "new": "",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_a_tab_label",
      "two_tabs_with_the_same_label_return_both_sessions",
      "herdr_flag_with_a_custom_tab_name_lists_only_its_session"
    ]
  },
  {
    "break": "workspace labels are not matched",
    "file": "clyde/src/herdr.rs",
    "old": "is_match(&l.workspace) || ",
    "new": "",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_a_workspace_label",
      "herdr_flag_with_a_workspace_name_lists_only_its_session"
    ]
  },
  {
    "break": "only the last location of a session is kept",
    "file": "clyde/src/herdr.rs",
    "old": "locations.push(location);",
    "new": "*locations = vec![location];",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "one_session_in_two_panes_has_two_locations_in_pane_order",
      "herdr_flag_shows_every_location_of_a_returned_session"
    ]
  },
  {
    "break": "duplicate locations are kept",
    "file": "clyde/src/herdr.rs",
    "old": "if !locations.contains(&location) {",
    "new": "if true {",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "one_session_in_two_panes_of_one_tab_has_one_location"
    ]
  },
  {
    "break": "the terminal label is tab/workspace",
    "file": "clyde/src/herdr.rs",
    "old": "format!(\"{}/{}\", l.workspace, l.tab)",
    "new": "format!(\"{}/{}\", l.tab, l.workspace)",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "terminal_label_is_workspace_slash_tab",
      "herdr_label_follows_the_location_on_a_terminal"
    ]
  },
  {
    "break": "control characters reach the terminal",
    "file": "clyde/src/herdr.rs",
    "old": "Some(label.replace(char::is_control, \"\"))",
    "new": "Some(label)",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "terminal_label_strips_control_characters"
    ]
  },
  {
    "break": "a stopped server is a failure, so unflagged commands warn",
    "file": "clyde/src/herdr.rs",
    "old": "const SERVER_NOT_RUNNING: &str = \"server_not_running\";",
    "new": "const SERVER_NOT_RUNNING: &str = \"server_gone\";",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "server_not_running_is_unavailable",
      "herdr_with_nothing_to_label_leaves_ls_and_search_byte_identical"
    ]
  },
  {
    "break": "the exit status is not checked for a stopped server",
    "file": "clyde/src/herdr.rs",
    "old": "if output.status.code() == Some(1)",
    "new": "if true",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "any_other_failed_exit_is_failed"
    ]
  },
  {
    "break": "unparseable output reads as nothing open",
    "file": "clyde/src/herdr.rs",
    "old": "return HerdrIndex::parse(&output.stdout);",
    "new": "return Ok(HerdrIndex::parse(&output.stdout).unwrap_or_default());",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "unparseable_stdout_is_failed"
    ]
  },
  {
    "break": "a failure cause keeps its newlines",
    "file": "clyde/src/herdr.rs",
    "old": "cause.to_string().replace(char::is_control, \" \").trim().to_string()",
    "new": "cause.to_string()",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "failed_cause_is_one_line_without_control_characters",
      "herdr_failure_warns_once_and_leaves_ls_and_search_unlabeled"
    ]
  },
  {
    "break": "a missing binary is a failure",
    "file": "clyde/src/herdr.rs",
    "old": "HerdrError::Unavailable(\"`herdr` is not on PATH\".to_string())",
    "new": "HerdrError::failed(\"spawn failed\")",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "only_a_missing_binary_is_unavailable_at_spawn",
      "herdr_flag_fails_when_herdr_is_unavailable"
    ]
  },
  {
    "break": "--herdr treats a failed lookup as nothing open",
    "file": "clyde/src/herdr.rs",
    "old": "let index = snapshot().map_err(|e| eyre::eyre!(\"cannot look up {name:?} in herdr: {e}\"))?;",
    "new": "let index = labels_for(1);",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_fails_when_the_snapshot_fails",
      "herdr_flag_fails_when_herdr_is_unavailable"
    ]
  },
  {
    "break": "ls --herdr does not filter in the query",
    "file": "clyde/src/main.rs",
    "old": "session_ids: found.as_ref().map(|f| f.session_ids.clone()),",
    "new": "session_ids: None,",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_match_is_not_lost_to_limit"
    ]
  },
  {
    "break": "unlisted sessions are not reported",
    "file": "clyde/src/herdr.rs",
    "old": "if unlisted == 0 {",
    "new": "if true {",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_counts_open_sessions_that_are_not_listed"
    ]
  },
  {
    "break": "the reindex runs before the name is checked",
    "file": "clyde/src/main.rs",
    "old": "let found = args.herdr.as_deref().map(herdr::find).transpose()?;\n    lazy_reindex(db, args.no_reindex);",
    "new": "lazy_reindex(db, args.no_reindex);\n    let found = args.herdr.as_deref().map(herdr::find).transpose()?;",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_with_an_unknown_name_fails_before_the_lazy_reindex"
    ]
  },
  {
    "break": "ls is not labeled",
    "file": "clyde/src/main.rs",
    "old": "None => herdr::labels_for(records.len()),",
    "new": "None => HerdrIndex::default(),",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_the_open_sessions_in_ls_and_changes_nothing_else"
    ]
  },
  {
    "break": "search is not labeled",
    "file": "clyde/src/main.rs",
    "old": "print_hits(&results, &herdr::labels_for(results.results.len()));",
    "new": "print_hits(&results, &HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_the_open_sessions_in_search_beside_the_record"
    ]
  },
  {
    "break": "the resume and move candidates are not labeled",
    "file": "clyde/src/resume.rs",
    "old": "print_hits(&results, &herdr::labels_for(results.results.len()));",
    "new": "print_hits(&results, &herdr::HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_match_between_search_and_the_resume_and_move_candidates"
    ]
  },
  {
    "break": "the recent list is not labeled",
    "file": "clyde/src/resume.rs",
    "old": "print_records(&records, &herdr::labels_for(records.len()));",
    "new": "print_records(&records, &herdr::HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_match_between_ls_and_the_resume_recent_list"
    ]
  },
  {
    "break": "herdr is asked with no rows to label",
    "file": "clyde/src/herdr.rs",
    "old": "if rows == 0 {",
    "new": "if rows == usize::MAX {",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_is_not_asked_when_there_are_no_rows_to_label"
    ]
  },
  {
    "break": "a hung herdr is waited on for longer",
    "file": "clyde/src/herdr.rs",
    "old": "Duration::from_secs(2)",
    "new": "Duration::from_secs(4)",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_that_hangs_is_killed_and_reported_as_a_failure"
    ]
  }
]
```

## Phase 3: Docs
### Design decisions
- The README section is its own heading ahead of "Moving sessions": `README.md`, "Finding sessions by herdr tab", because the README had no section on `ls` or `search` to extend.
- The skill section sits after the `move` section: `plugin/skills/sessions/SKILL.md`, "herdr lookup is CLI-only", which matches how the other CLI-only verb is documented.
- The README example uses the public name `clyde` and a made-up session id and title.

### Deviations
- Both files say more than the two facts the doc lists: the label format, the piped JSON key, the unlisted-session count, the exit 1 cases and the missing MCP lookup, all read from `clyde/src/herdr.rs` and `clyde/src/main.rs`.

### Tradeoffs
- The skill repeats a short form of the README's limits vs linking to the README: an installed plugin does not carry the README.

### Open questions
- None.

### Tests proven to fail

```bite
[
  {"no-new-tests": "documentation text only: README.md and the sessions skill, with no code or behavior change"}
]
```

## Phase 2: herdr module, flag and labels (implementation audit fixes)
### Design decisions
- `error.message` is optional in `clyde/src/herdr.rs:ErrorBody`. The doc defines `Unavailable` by exit 1 plus the code alone, so a missing message now gets a fallback text instead of reading as `Failed`.
- The fixture in `clyde/tests/herdr.rs` removes `CLAUDE_CODE_PROJECT_DIR_NAME`, as `move.rs` and `stage.rs` do. With it set, `move` refuses before it prints the candidates and one test failed.

### Deviations
- Two sentences of the planning doc now match the code: `--limit` is a listed cause of unlisted sessions, and the terminal label strips control characters rather than whole escape sequences. Both supersede the Phase 2 deviations above.

### Tradeoffs
- Not changed, session ids and the `--herdr` name in the debug log: nothing shows at the default level, and `Db::list` and `Db::search` already log filters and query text.
- Not changed, the debug prefix `proc::OutputFiles::collect` that replaced `proc::run_with_payload`: the text is for debugging only, and the label still names the command.
- Not changed, one warning on `ls` and `search` when the temp directory is unusable: the doc says a temp-file failure must never look like a missing binary.

### Open questions
- None.

### Tests proven to fail

```bite
[
  {
    "break": "a pane whose Claude has exited still counts as open",
    "file": "clyde/src/herdr.rs",
    "old": "if pane.agent.as_deref() != Some(CLAUDE) {",
    "new": "if pane.agent.as_deref() == Some(\"no-such-agent\") {",
    "run": "cargo test -p clyde herdr",
    "tests": [
      "pane_whose_claude_has_exited_is_ignored"
    ]
  },
  {
    "break": "clyde looks for another agent's panes",
    "file": "clyde/src/herdr.rs",
    "old": "const CLAUDE: &str = \"claude\";",
    "new": "const CLAUDE: &str = \"codex\";",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "pane_running_another_agent_is_ignored"
    ]
  },
  {
    "break": "the agent of agent_session is not checked",
    "file": "clyde/src/herdr.rs",
    "old": "session.agent != CLAUDE || ",
    "new": "",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_with_another_agents_session_is_ignored"
    ]
  },
  {
    "break": "agent_session.kind path is read as a session id",
    "file": "clyde/src/herdr.rs",
    "old": "const SESSION_ID_KIND: &str = \"id\";",
    "new": "const SESSION_ID_KIND: &str = \"path\";",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_session_that_is_not_an_id_is_ignored"
    ]
  },
  {
    "break": "a Claude pane with no agent_session is an error",
    "file": "clyde/src/herdr.rs",
    "old": "            pane.pane_id\n        );\n        return Ok(None);",
    "new": "            pane.pane_id\n        );\n        return Err(HerdrError::failed(\"no session id\"));",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_without_an_agent_session_is_ignored"
    ]
  },
  {
    "break": "an empty session id is accepted",
    "file": "clyde/src/herdr.rs",
    "old": "if session.value.is_empty() {",
    "new": "if false {",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "empty_session_id_is_failed"
    ]
  },
  {
    "break": "a Claude pane with an unknown tab or workspace is skipped",
    "file": "clyde/src/herdr.rs",
    "old": ") else {\n                return Err(",
    "new": ") else {\n                if true {\n                    continue;\n                }\n                return Err(",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "claude_pane_with_an_unknown_tab_or_workspace_is_failed"
    ]
  },
  {
    "break": "a missing list reads as empty",
    "file": "clyde/src/herdr.rs",
    "old": "    workspaces: Vec<Workspace>,\n    tabs: Vec<Tab>,\n    panes: Vec<Pane>,",
    "new": "    #[serde(default)]\n    workspaces: Vec<Workspace>,\n    #[serde(default)]\n    tabs: Vec<Tab>,\n    #[serde(default)]\n    panes: Vec<Pane>,",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "a_missing_list_is_failed"
    ]
  },
  {
    "break": "matching is case-sensitive",
    "file": "clyde/src/herdr.rs",
    "old": "let name = name.to_lowercase();\n        let is_match = |label: &str| label.to_lowercase() == name;",
    "new": "let is_match = |label: &str| label == name;",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_ignoring_case",
      "herdr_flag_with_a_custom_tab_name_lists_only_its_session"
    ]
  },
  {
    "break": "matching is by substring",
    "file": "clyde/src/herdr.rs",
    "old": "label.to_lowercase() == name;",
    "new": "label.to_lowercase().contains(&name);",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "matches_the_whole_label_only"
    ]
  },
  {
    "break": "an unknown name matches no sessions instead of failing",
    "file": "clyde/src/herdr.rs",
    "old": "if !self.labels.iter()",
    "new": "if false && !self.labels.iter()",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "unknown_name_is_no_such_label",
      "herdr_flag_with_an_unknown_name_fails_and_names_it"
    ]
  },
  {
    "break": "only labels with an open session are known",
    "file": "clyde/src/herdr.rs",
    "old": "workspaces\n            .values()\n            .chain(tabs.values())\n            .map(|l| l.to_string())\n            .collect();",
    "new": "sessions.values().flatten().flat_map(|l| [l.workspace.clone(), l.tab.clone()]).collect();",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "label_with_no_claude_session_matches_no_sessions",
      "herdr_flag_with_no_claude_session_in_the_match_lists_nothing"
    ]
  },
  {
    "break": "tab labels are not matched",
    "file": "clyde/src/herdr.rs",
    "old": " || is_match(&l.tab)",
    "new": "",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_a_tab_label",
      "two_tabs_with_the_same_label_return_both_sessions",
      "herdr_flag_with_a_custom_tab_name_lists_only_its_session"
    ]
  },
  {
    "break": "workspace labels are not matched",
    "file": "clyde/src/herdr.rs",
    "old": "is_match(&l.workspace) || ",
    "new": "",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "matches_a_workspace_label",
      "herdr_flag_with_a_workspace_name_lists_only_its_session"
    ]
  },
  {
    "break": "only the last location of a session is kept",
    "file": "clyde/src/herdr.rs",
    "old": "locations.push(location);",
    "new": "*locations = vec![location];",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "one_session_in_two_panes_has_two_locations_in_pane_order",
      "herdr_flag_shows_every_location_of_a_returned_session"
    ]
  },
  {
    "break": "duplicate locations are kept",
    "file": "clyde/src/herdr.rs",
    "old": "if !locations.contains(&location) {",
    "new": "if true {",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "one_session_in_two_panes_of_one_tab_has_one_location"
    ]
  },
  {
    "break": "the terminal label is tab/workspace",
    "file": "clyde/src/herdr.rs",
    "old": "format!(\"{}/{}\", l.workspace, l.tab)",
    "new": "format!(\"{}/{}\", l.tab, l.workspace)",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "terminal_label_is_workspace_slash_tab",
      "herdr_label_follows_the_location_on_a_terminal"
    ]
  },
  {
    "break": "control characters reach the terminal",
    "file": "clyde/src/herdr.rs",
    "old": "Some(label.replace(char::is_control, \"\"))",
    "new": "Some(label)",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "terminal_label_strips_control_characters"
    ]
  },
  {
    "break": "a stopped server is a failure, so unflagged commands warn",
    "file": "clyde/src/herdr.rs",
    "old": "const SERVER_NOT_RUNNING: &str = \"server_not_running\";",
    "new": "const SERVER_NOT_RUNNING: &str = \"server_gone\";",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "server_not_running_is_unavailable",
      "herdr_with_nothing_to_label_leaves_ls_and_search_byte_identical"
    ]
  },
  {
    "break": "the exit status is not checked for a stopped server",
    "file": "clyde/src/herdr.rs",
    "old": "if output.status.code() == Some(1)",
    "new": "if true",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "any_other_failed_exit_is_failed"
    ]
  },
  {
    "break": "unparseable output reads as nothing open",
    "file": "clyde/src/herdr.rs",
    "old": "return HerdrIndex::parse(&output.stdout);",
    "new": "return Ok(HerdrIndex::parse(&output.stdout).unwrap_or_default());",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "unparseable_stdout_is_failed"
    ]
  },
  {
    "break": "a failure cause keeps its newlines",
    "file": "clyde/src/herdr.rs",
    "old": "cause.to_string().replace(char::is_control, \" \").trim().to_string()",
    "new": "cause.to_string()",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "failed_cause_is_one_line_without_control_characters",
      "herdr_failure_warns_once_and_leaves_ls_and_search_unlabeled"
    ]
  },
  {
    "break": "a missing binary is a failure",
    "file": "clyde/src/herdr.rs",
    "old": "HerdrError::Unavailable(\"`herdr` is not on PATH\".to_string())",
    "new": "HerdrError::failed(\"spawn failed\")",
    "run": "cargo test -p clyde --no-fail-fast herdr",
    "tests": [
      "only_a_missing_binary_is_unavailable_at_spawn",
      "herdr_flag_fails_when_herdr_is_unavailable"
    ]
  },
  {
    "break": "--herdr treats a failed lookup as nothing open",
    "file": "clyde/src/herdr.rs",
    "old": "let index = snapshot().map_err(|e| eyre::eyre!(\"cannot look up {name:?} in herdr: {e}\"))?;",
    "new": "let index = labels_for(1);",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_fails_when_the_snapshot_fails",
      "herdr_flag_fails_when_herdr_is_unavailable"
    ]
  },
  {
    "break": "ls --herdr does not filter in the query",
    "file": "clyde/src/main.rs",
    "old": "session_ids: found.as_ref().map(|f| f.session_ids.clone()),",
    "new": "session_ids: None,",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_match_is_not_lost_to_limit"
    ]
  },
  {
    "break": "unlisted sessions are not reported",
    "file": "clyde/src/herdr.rs",
    "old": "if unlisted == 0 {",
    "new": "if true {",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_counts_open_sessions_that_are_not_listed"
    ]
  },
  {
    "break": "the reindex runs before the name is checked",
    "file": "clyde/src/main.rs",
    "old": "let found = args.herdr.as_deref().map(herdr::find).transpose()?;\n    lazy_reindex(db, args.no_reindex);",
    "new": "lazy_reindex(db, args.no_reindex);\n    let found = args.herdr.as_deref().map(herdr::find).transpose()?;",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_flag_with_an_unknown_name_fails_before_the_lazy_reindex"
    ]
  },
  {
    "break": "ls is not labeled",
    "file": "clyde/src/main.rs",
    "old": "None => herdr::labels_for(records.len()),",
    "new": "None => HerdrIndex::default(),",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_the_open_sessions_in_ls_and_changes_nothing_else"
    ]
  },
  {
    "break": "search is not labeled",
    "file": "clyde/src/main.rs",
    "old": "print_hits(&results, &herdr::labels_for(results.results.len()));",
    "new": "print_hits(&results, &HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_the_open_sessions_in_search_beside_the_record"
    ]
  },
  {
    "break": "the resume and move candidates are not labeled",
    "file": "clyde/src/resume.rs",
    "old": "print_hits(&results, &herdr::labels_for(results.results.len()));",
    "new": "print_hits(&results, &herdr::HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_match_between_search_and_the_resume_and_move_candidates"
    ]
  },
  {
    "break": "the recent list is not labeled",
    "file": "clyde/src/resume.rs",
    "old": "print_records(&records, &herdr::labels_for(records.len()));",
    "new": "print_records(&records, &herdr::HerdrIndex::default());",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_labels_match_between_ls_and_the_resume_recent_list"
    ]
  },
  {
    "break": "herdr is asked with no rows to label",
    "file": "clyde/src/herdr.rs",
    "old": "if rows == 0 {",
    "new": "if rows == usize::MAX {",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_is_not_asked_when_there_are_no_rows_to_label"
    ]
  },
  {
    "break": "a hung herdr is waited on for longer",
    "file": "clyde/src/herdr.rs",
    "old": "Duration::from_secs(2)",
    "new": "Duration::from_secs(4)",
    "run": "cargo test -p clyde --test herdr",
    "tests": [
      "herdr_that_hangs_is_killed_and_reported_as_a_failure"
    ]
  },
  {
    "break": "a stopped server must send a message",
    "file": "clyde/src/herdr.rs",
    "old": "    message: Option<String>,",
    "new": "    #[serde(deserialize_with = \"Option::deserialize\")]\n    message: Option<String>,",
    "run": "cargo test -p clyde --bin clyde herdr::",
    "tests": [
      "server_not_running_without_a_message_is_unavailable"
    ]
  }
]
```
