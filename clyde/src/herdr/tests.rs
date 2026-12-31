#![allow(clippy::unwrap_used)]

use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use serde_json::json;

use super::*;

const SID_ALPHA: &str = "aaaa1111-0000-4000-8000-000000000001";
const SID_BRAVO: &str = "bbbb2222-0000-4000-8000-000000000002";

fn workspace(id: &str, label: &str) -> Value {
    json!({"workspace_id": id, "label": label, "number": 1})
}

fn tab(id: &str, label: &str) -> Value {
    json!({"tab_id": id, "label": label, "number": 1})
}

fn claude_pane(id: &str, workspace_id: &str, tab_id: &str, session_id: &str) -> Value {
    json!({
        "pane_id": id, "workspace_id": workspace_id, "tab_id": tab_id, "agent": "claude",
        "agent_session": {"agent": "claude", "kind": "id", "source": "herdr:claude", "value": session_id},
    })
}

fn parse(workspaces: Value, tabs: Value, panes: Value) -> Result<HerdrIndex, HerdrError> {
    let doc = json!({
        "id": "cli:api:snapshot",
        "result": {"snapshot": {"workspaces": workspaces, "tabs": tabs, "panes": panes}},
    });
    HerdrIndex::parse(doc.to_string().as_bytes())
}

/// alpha in `Garden/roses`, bravo in `Workshop/1`.
fn two_open() -> HerdrIndex {
    parse(
        json!([workspace("w1", "Garden"), workspace("w2", "Workshop")]),
        json!([tab("w1:t1", "roses"), tab("w2:t1", "1")]),
        json!([
            claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
            claude_pane("p2", "w2", "w2:t1", SID_BRAVO)
        ]),
    )
    .unwrap()
}

/// One workspace and tab holding exactly `pane`.
fn single(pane: Value) -> Result<HerdrIndex, HerdrError> {
    parse(
        json!([workspace("w1", "Garden")]),
        json!([tab("w1:t1", "roses")]),
        json!([pane]),
    )
}

fn sessions(ids: &[&str]) -> Match {
    Match::Sessions(ids.iter().map(|id| id.to_string()).collect())
}

fn output(code: i32, stdout: &str, stderr: &str) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

fn assert_failed(result: Result<HerdrIndex, HerdrError>, cause: &str) {
    match result {
        Err(HerdrError::Failed(message)) => assert!(message.contains(cause), "{message:?} lacks {cause:?}"),
        other => panic!("expected Failed containing {cause:?}, got {other:?}"),
    }
}

#[test]
fn matches_a_tab_label() {
    assert_eq!(two_open().matching("roses"), sessions(&[SID_ALPHA]));
}

#[test]
fn matches_a_workspace_label() {
    assert_eq!(two_open().matching("Workshop"), sessions(&[SID_BRAVO]));
}

#[test]
fn matches_ignoring_case() {
    let index = two_open();
    assert_eq!(index.matching("gARDEN"), sessions(&[SID_ALPHA]));
    assert_eq!(index.matching("ROSES"), sessions(&[SID_ALPHA]));
}

#[test]
fn matches_the_whole_label_only() {
    let index = parse(
        json!([workspace("w1", "Garden")]),
        json!([tab("w1:t1", "1"), tab("w1:t10", "10")]),
        json!([
            claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
            claude_pane("p2", "w1", "w1:t10", SID_BRAVO)
        ]),
    )
    .unwrap();
    assert_eq!(index.matching("1"), sessions(&[SID_ALPHA]));
}

#[test]
fn unknown_name_is_no_such_label() {
    assert_eq!(two_open().matching("cellar"), Match::NoSuchLabel);
}

#[test]
fn label_with_no_claude_session_matches_no_sessions() {
    let index = parse(
        json!([workspace("w1", "Garden")]),
        json!([tab("w1:t1", "roses")]),
        json!([]),
    )
    .unwrap();
    assert_eq!(index.matching("garden"), sessions(&[]));
}

#[test]
fn two_tabs_with_the_same_label_return_both_sessions() {
    let index = parse(
        json!([workspace("w1", "Garden"), workspace("w2", "Workshop")]),
        json!([tab("w1:t1", "notes"), tab("w2:t1", "notes")]),
        json!([
            claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
            claude_pane("p2", "w2", "w2:t1", SID_BRAVO)
        ]),
    )
    .unwrap();
    assert_eq!(index.matching("notes"), sessions(&[SID_ALPHA, SID_BRAVO]));
}

/// Workshop sorts after Garden, so pane order is what puts it first.
#[test]
fn one_session_in_two_panes_has_two_locations_in_pane_order() {
    let index = parse(
        json!([workspace("w1", "Garden"), workspace("w2", "Workshop")]),
        json!([tab("w1:t1", "roses"), tab("w2:t1", "1")]),
        json!([
            claude_pane("p1", "w2", "w2:t1", SID_ALPHA),
            claude_pane("p2", "w1", "w1:t1", SID_ALPHA)
        ]),
    )
    .unwrap();
    assert_eq!(
        index.terminal_label(SID_ALPHA).as_deref(),
        Some("Workshop/1, Garden/roses")
    );
    assert_eq!(index.matching("garden"), sessions(&[SID_ALPHA]));
}

#[test]
fn one_session_in_two_panes_of_one_tab_has_one_location() {
    let index = parse(
        json!([workspace("w1", "Garden")]),
        json!([tab("w1:t1", "roses")]),
        json!([
            claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
            claude_pane("p2", "w1", "w1:t1", SID_ALPHA)
        ]),
    )
    .unwrap();
    assert_eq!(index.terminal_label(SID_ALPHA).as_deref(), Some("Garden/roses"));
}

#[test]
fn pane_running_another_agent_is_ignored() {
    let mut pane = claude_pane("p1", "w1", "w1:t1", SID_ALPHA);
    pane["agent"] = json!("codex");
    pane["agent_session"]["agent"] = json!("codex");
    assert_eq!(single(pane).unwrap().matching("roses"), sessions(&[]));
}

#[test]
fn claude_pane_with_another_agents_session_is_ignored() {
    let mut pane = claude_pane("p1", "w1", "w1:t1", SID_ALPHA);
    pane["agent_session"]["agent"] = json!("codex");
    assert_eq!(single(pane).unwrap().matching("roses"), sessions(&[]));
}

#[test]
fn claude_session_that_is_not_an_id_is_ignored() {
    let mut pane = claude_pane("p1", "w1", "w1:t1", SID_ALPHA);
    pane["agent_session"]["kind"] = json!("path");
    assert_eq!(single(pane).unwrap().matching("roses"), sessions(&[]));
}

#[test]
fn claude_pane_without_an_agent_session_is_ignored() {
    let pane = json!({"pane_id": "p1", "workspace_id": "w1", "tab_id": "w1:t1", "agent": "claude"});
    assert_eq!(single(pane).unwrap().matching("roses"), sessions(&[]));
}

/// herdr keeps the session id of a Claude that has exited; the pane is only a shell now.
#[test]
fn pane_whose_claude_has_exited_is_ignored() {
    let mut pane = claude_pane("p1", "w1", "w1:t1", SID_ALPHA);
    pane["agent"] = Value::Null;
    let index = single(pane).unwrap();
    assert_eq!(index.matching("roses"), sessions(&[]));
    assert_eq!(index.terminal_label(SID_ALPHA), None);
}

#[test]
fn empty_session_id_is_failed() {
    assert_failed(
        single(claude_pane("p1", "w1", "w1:t1", "")),
        "empty claude session id for pane \"p1\"",
    );
}

#[test]
fn claude_pane_with_an_unknown_tab_or_workspace_is_failed() {
    assert_failed(single(claude_pane("p1", "w1", "w9:t9", SID_ALPHA)), "no tab \"w9:t9\"");
    assert_failed(
        single(claude_pane("p1", "w9", "w1:t1", SID_ALPHA)),
        "workspace \"w9\" for pane",
    );
}

#[test]
fn a_missing_list_is_failed() {
    for missing in ["workspaces", "tabs", "panes"] {
        let mut snapshot = json!({"workspaces": [], "tabs": [], "panes": []});
        snapshot.as_object_mut().unwrap().remove(missing);
        let doc = json!({"result": {"snapshot": snapshot}}).to_string();
        assert_failed(HerdrIndex::parse(doc.as_bytes()), &format!("missing field `{missing}`"));
    }
}

#[test]
fn terminal_label_is_workspace_slash_tab() {
    let index = two_open();
    assert_eq!(index.terminal_label(SID_ALPHA).as_deref(), Some("Garden/roses"));
    assert_eq!(index.terminal_label("cccc3333-0000-4000-8000-000000000003"), None);
}

#[test]
fn terminal_label_strips_control_characters() {
    let index = parse(
        json!([workspace("w1", "Garden")]),
        json!([tab("w1:t1", "ro\u{1b}[2Jses\n\u{7}")]),
        json!([claude_pane("p1", "w1", "w1:t1", SID_ALPHA)]),
    )
    .unwrap();
    // With ESC gone, what is left of the sequence is plain text a terminal cannot act on.
    assert_eq!(index.terminal_label(SID_ALPHA).as_deref(), Some("Garden/ro[2Jses"));
}

#[test]
fn server_not_running_is_unavailable() {
    let stderr = r#"{"id":"x","error":{"code":"server_not_running","message":"no herdr server is running at /x"}}"#;
    assert_eq!(
        read_output(&output(1, "", stderr)).unwrap_err(),
        HerdrError::Unavailable("no herdr server is running at /x".to_string())
    );
}

#[test]
fn server_not_running_without_a_message_is_unavailable() {
    let stderr = r#"{"error":{"code":"server_not_running"}}"#;
    assert_eq!(
        read_output(&output(1, "", stderr)).unwrap_err(),
        HerdrError::Unavailable("no herdr server is running".to_string())
    );
}

#[test]
fn any_other_failed_exit_is_failed() {
    let other_code = r#"{"error":{"code":"protocol_mismatch","message":"m"}}"#;
    assert_failed(read_output(&output(1, "", other_code)), "protocol_mismatch");
    let other_status = r#"{"error":{"code":"server_not_running","message":"m"}}"#;
    assert_failed(read_output(&output(2, "", other_status)), "exit status: 2");
    assert_failed(read_output(&output(1, "", "")), "exit status: 1");
}

#[test]
fn unparseable_stdout_is_failed() {
    assert_failed(read_output(&output(0, "not json", "")), "unexpected document");
}

#[test]
fn failed_cause_is_one_line_without_control_characters() {
    assert_eq!(
        HerdrError::failed("one\ntwo\u{1b}[2J\n"),
        HerdrError::Failed("one two [2J".to_string())
    );
}

#[test]
fn only_a_missing_binary_is_unavailable_at_spawn() {
    assert!(matches!(
        spawn_error(&ErrorKind::NotFound.into()),
        HerdrError::Unavailable(_)
    ));
    assert!(matches!(
        spawn_error(&ErrorKind::PermissionDenied.into()),
        HerdrError::Failed(_)
    ));
}
