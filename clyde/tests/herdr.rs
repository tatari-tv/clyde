//! Integration tests for the herdr lookup and labels: `session ls --herdr <name>`, and the labels on
//! `ls`, `search`, `resume` and `move` listings.
//!
//! The `tests/move.rs` shape: the real `clyde` binary, a catalog in a tempdir, `HOME` and the XDG
//! roots pointed into it. `PATH` holds ONLY a fake `herdr`, so stubs call other tools by full path.
//! `Command::output` pipes stdout and gives a null stdin; the terminal case runs under util-linux
//! `script`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Open in `Garden/roses`.
const SID_ALPHA: &str = "abcd1111-7a3b-4a9c-93b1-6e2a90d1f042";
/// Open in `Workshop/1`.
const SID_BRAVO: &str = "abcd2222-1e22-4f5a-b91c-1234567890ab";
/// In the catalog, the most recent, and not open.
const SID_CLOSED: &str = "fe0f3333-1e22-4f5a-b91c-1234567890ab";
/// Open in `Workshop/1` and not in the catalog.
const SID_UNKNOWN: &str = "beef4444-1e22-4f5a-b91c-1234567890ab";

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    /// Three cataloged sessions whose prompts all contain `migrate`, oldest first.
    fn new() -> Self {
        let fx = Self {
            tmp: TempDir::new().expect("tempdir"),
        };
        fs::create_dir_all(fx.bin()).unwrap();
        fx.seed(SID_ALPHA, "alpha", "migrate the kubernetes ingress", 3);
        fx.seed(SID_BRAVO, "bravo", "migrate the terraform state", 2);
        fx.seed(SID_CLOSED, "closed", "migrate the postgres cluster", 1);
        fx.reindex();
        fx
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn bin(&self) -> PathBuf {
        self.root().join("bin")
    }

    fn transcript(&self, id: &str, project: &str) -> PathBuf {
        self.root()
            .join(".claude/projects")
            .join(format!("-work-{project}"))
            .join(format!("{id}.jsonl"))
    }

    fn seed(&self, id: &str, project: &str, prompt: &str, days_old: u64) {
        let cwd = self.root().join("work").join(project);
        fs::create_dir_all(&cwd).unwrap();
        let path = self.transcript(id, project);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let line = json!({
            "type": "user", "cwd": cwd, "gitBranch": "main",
            "timestamp": "2026-10-20T10:00:00Z", "message": {"content": prompt},
        });
        fs::write(&path, format!("{line}\n")).unwrap();
        let mtime = SystemTime::now() - Duration::from_secs(days_old * 86_400);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    fn clyde(&self) -> Command {
        let root = self.root();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_clyde"));
        cmd.arg("--db")
            .arg(root.join("sessions.db"))
            .arg("session")
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("xdg-config"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("XDG_CACHE_HOME", root.join("xdg-cache"))
            .env("PATH", self.bin())
            .env_remove("CLAUDE_CODE_PROJECT_DIR_NAME")
            .current_dir(&root);
        cmd
    }

    fn reindex(&self) {
        let out = self.clyde().arg("reindex").output().unwrap();
        assert!(out.status.success(), "reindex failed: {out:?}");
    }

    /// Run a `clyde session` command without the lazy reindex.
    fn run(&self, args: &[&str]) -> Output {
        self.clyde().args(args).arg("--no-reindex").output().unwrap()
    }

    /// Install a `herdr` that prints a snapshot, and records that it ran.
    fn herdr_running(&self, workspaces: Value, tabs: Value, panes: Value) {
        let doc = json!({
            "id": "cli:api:snapshot",
            "result": {"snapshot": {"workspaces": workspaces, "tabs": tabs, "panes": panes}},
        });
        let snapshot = self.root().join("snapshot.json");
        fs::write(&snapshot, doc.to_string()).unwrap();
        common::stub_herdr(
            &self.bin(),
            &format!(
                "[ \"$*\" = 'api snapshot' ] || exit 64\n: > '{}'\nexec /bin/cat '{}'",
                self.herdr_ran_marker().display(),
                snapshot.display()
            ),
        );
    }

    fn herdr_ran_marker(&self) -> PathBuf {
        self.root().join("herdr-ran")
    }

    /// alpha in `Garden/roses`, bravo in `Workshop/1`, and an empty workspace `Cellar`.
    fn herdr_with_two_open(&self) {
        self.herdr_running(
            json!([
                {"workspace_id": "w1", "label": "Garden"},
                {"workspace_id": "w2", "label": "Workshop"},
                {"workspace_id": "w3", "label": "Cellar"},
            ]),
            json!([
                {"tab_id": "w1:t1", "label": "roses"},
                {"tab_id": "w2:t1", "label": "1"},
                {"tab_id": "w3:t1", "label": "1"},
            ]),
            json!([
                claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
                claude_pane("p2", "w2", "w2:t1", SID_BRAVO),
                {"pane_id": "p3", "workspace_id": "w3", "tab_id": "w3:t1"},
            ]),
        );
    }
}

fn claude_pane(id: &str, workspace_id: &str, tab_id: &str, session_id: &str) -> Value {
    json!({
        "pane_id": id, "workspace_id": workspace_id, "tab_id": tab_id, "agent": "claude",
        "agent_session": {"agent": "claude", "kind": "id", "source": "herdr:claude", "value": session_id},
    })
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout_json(out: &Output) -> Value {
    serde_json::from_str(&stdout(out)).unwrap_or_else(|e| panic!("stdout is not JSON: {e}: {out:?}"))
}

/// The ids of a successful `ls`, in listing order.
fn listed(out: &Output) -> Vec<String> {
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    stdout_json(out)
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["session-id"].as_str().unwrap().to_string())
        .collect()
}

fn assert_fails(out: &Output, message: &str) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stdout(out).is_empty(), "a failed lookup prints no listing: {out:?}");
    assert!(stderr(out).contains(message), "stderr lacks {message:?}: {out:?}");
}

/// Drop every `herdr` key, giving what the same command prints with no labels.
fn without_labels(mut rows: Value) -> Value {
    for row in rows.as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("herdr");
    }
    rows
}

#[test]
fn herdr_flag_with_a_custom_tab_name_lists_only_its_session() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let out = fx.run(&["ls", "--herdr", "Roses"]);
    assert_eq!(listed(&out), [SID_ALPHA]);
    assert_eq!(
        stdout_json(&out)[0]["herdr"],
        json!([{"workspace": "Garden", "tab": "roses"}])
    );
    assert_eq!(stderr(&out), "", "every match is listed");
}

#[test]
fn herdr_flag_with_a_workspace_name_lists_only_its_session() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    assert_eq!(listed(&fx.run(&["ls", "--herdr", "workshop"])), [SID_BRAVO]);
}

/// alpha is the oldest session, so a limit applied before the filter would return nothing.
#[test]
fn herdr_flag_match_is_not_lost_to_limit() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let out = fx.run(&["ls", "--herdr", "roses", "--limit", "1"]);
    assert_eq!(listed(&out), [SID_ALPHA]);
}

#[test]
fn herdr_flag_shows_every_location_of_a_returned_session() {
    let fx = Fixture::new();
    fx.herdr_running(
        json!([{"workspace_id": "w1", "label": "Garden"}, {"workspace_id": "w2", "label": "Workshop"}]),
        json!([{"tab_id": "w1:t1", "label": "roses"}, {"tab_id": "w2:t1", "label": "1"}]),
        json!([
            claude_pane("p1", "w1", "w1:t1", SID_ALPHA),
            claude_pane("p2", "w2", "w2:t1", SID_ALPHA)
        ]),
    );
    assert_eq!(
        stdout_json(&fx.run(&["ls", "--herdr", "roses"]))[0]["herdr"],
        json!([{"workspace": "Garden", "tab": "roses"}, {"workspace": "Workshop", "tab": "1"}])
    );
}

#[test]
fn herdr_flag_with_no_claude_session_in_the_match_lists_nothing() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let out = fx.run(&["ls", "--herdr", "cellar"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out), "[]\n");
    assert_eq!(stderr(&out), "");
}

#[test]
fn herdr_flag_counts_open_sessions_that_are_not_listed() {
    let fx = Fixture::new();
    fx.herdr_running(
        json!([{"workspace_id": "w2", "label": "Workshop"}]),
        json!([{"tab_id": "w2:t1", "label": "1"}]),
        json!([
            claude_pane("p1", "w2", "w2:t1", SID_ALPHA),
            claude_pane("p2", "w2", "w2:t1", SID_BRAVO),
            claude_pane("p3", "w2", "w2:t1", SID_UNKNOWN)
        ]),
    );
    let out = fx.run(&["ls", "--herdr", "workshop"]);
    assert_eq!(listed(&out), [SID_BRAVO, SID_ALPHA]);
    assert_eq!(
        stderr(&out),
        "1 open session is not listed: not in the catalog, archived, or removed by another filter or --limit\n"
    );

    let out = fx.run(&["ls", "--herdr", "workshop", "--limit", "1"]);
    assert_eq!(listed(&out), [SID_BRAVO]);
    assert!(stderr(&out).starts_with("2 open sessions are not listed"), "{out:?}");
}

#[test]
fn herdr_flag_with_an_unknown_name_fails_and_names_it() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    assert_fails(
        &fx.run(&["ls", "--herdr", "attic"]),
        r#"no herdr tab or workspace is named "attic""#,
    );
}

/// `delta` is on disk and not yet cataloged, so listing it proves a reindex ran.
#[test]
fn herdr_flag_with_an_unknown_name_fails_before_the_lazy_reindex() {
    let fx = Fixture::new();
    fx.herdr_running(
        json!([{"workspace_id": "w1", "label": "Garden"}]),
        json!([{"tab_id": "w1:t1", "label": "roses"}]),
        json!([claude_pane("p1", "w1", "w1:t1", SID_UNKNOWN)]),
    );
    fx.seed(SID_UNKNOWN, "delta", "migrate the redis cache", 0);

    let out = fx.clyde().args(["ls", "--herdr", "attic"]).output().unwrap();
    assert_fails(&out, "attic");
    assert_eq!(listed(&fx.run(&["ls"])).len(), 3, "a bad name must not reindex");

    let out = fx.clyde().args(["ls", "--herdr", "roses"]).output().unwrap();
    assert_eq!(listed(&out), [SID_UNKNOWN]);
}

#[test]
fn herdr_flag_fails_when_herdr_is_unavailable() {
    let fx = Fixture::new();
    assert_fails(&fx.run(&["ls", "--herdr", "roses"]), "`herdr` is not on PATH");
    common::stub_herdr_not_running(&fx.bin());
    assert_fails(&fx.run(&["ls", "--herdr", "roses"]), "no herdr server is running");
}

#[test]
fn herdr_flag_fails_when_the_snapshot_fails() {
    let fx = Fixture::new();
    common::stub_herdr(&fx.bin(), "echo 'socket exploded' >&2\nexit 3");
    let out = fx.run(&["ls", "--herdr", "roses"]);
    assert_fails(&out, "socket exploded");
    assert_fails(&out, r#"cannot look up "roses" in herdr: "#);
}

#[test]
fn herdr_labels_the_open_sessions_in_ls_and_changes_nothing_else() {
    let fx = Fixture::new();
    let plain = stdout_json(&fx.run(&["ls"]));
    fx.herdr_with_two_open();
    let out = fx.run(&["ls"]);
    assert_eq!(listed(&out), [SID_CLOSED, SID_BRAVO, SID_ALPHA]);
    let labeled = stdout_json(&out);
    assert!(labeled[0].get("herdr").is_none(), "{labeled}");
    assert_eq!(labeled[1]["herdr"], json!([{"workspace": "Workshop", "tab": "1"}]));
    assert_eq!(labeled[2]["herdr"], json!([{"workspace": "Garden", "tab": "roses"}]));
    assert_eq!(without_labels(labeled), plain);
    assert_eq!(stderr(&out), "");
}

#[test]
fn herdr_labels_the_open_sessions_in_search_beside_the_record() {
    let fx = Fixture::new();
    let mut plain = stdout_json(&fx.run(&["search", "migrate"]));
    fx.herdr_with_two_open();
    let out = fx.run(&["search", "migrate"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let mut labeled = stdout_json(&out);
    let hits = labeled["results"].as_array().unwrap();
    assert_eq!(hits.len(), 3, "{labeled}");
    for hit in hits {
        let expected = match hit["record"]["session-id"].as_str().unwrap() {
            SID_ALPHA => Some(json!([{"workspace": "Garden", "tab": "roses"}])),
            SID_BRAVO => Some(json!([{"workspace": "Workshop", "tab": "1"}])),
            _ => None,
        };
        assert_eq!(hit.get("herdr"), expected.as_ref(), "{hit}");
        assert!(hit["record"].get("herdr").is_none(), "{hit}");
    }
    let hits = without_labels(labeled["results"].take());
    assert_eq!(hits, plain["results"].take());
    assert_eq!(labeled, plain);
}

/// Covers a missing binary, no server, and a running herdr where no listed session is open.
#[test]
fn herdr_with_nothing_to_label_leaves_ls_and_search_byte_identical() {
    let fx = Fixture::new();
    let commands: [&[&str]; 2] = [&["ls"], &["search", "migrate"]];
    let without_herdr = commands.map(|args| fx.run(args));
    for out in &without_herdr {
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(stderr(out), "");
    }

    common::stub_herdr_not_running(&fx.bin());
    let not_running = commands.map(|args| fx.run(args));
    fx.herdr_running(json!([]), json!([]), json!([]));
    let none_open = commands.map(|args| fx.run(args));

    assert_eq!(not_running, without_herdr);
    assert_eq!(none_open, without_herdr);
}

#[test]
fn herdr_failure_warns_once_and_leaves_ls_and_search_unlabeled() {
    let fx = Fixture::new();
    let commands: [&[&str]; 2] = [&["ls"], &["search", "migrate"]];
    let without_herdr = commands.map(|args| fx.run(args));
    common::stub_herdr(&fx.bin(), "printf 'socket\\nexploded\\n' >&2\nexit 3");
    for (args, plain) in commands.into_iter().zip(without_herdr) {
        let out = fx.run(args);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(out.stdout, plain.stdout);
        let warning = stderr(&out);
        assert_eq!(warning.lines().count(), 1, "one warning line: {warning:?}");
        assert!(warning.contains("no herdr labels: "), "{warning:?}");
        assert!(warning.contains("socket exploded"), "{warning:?}");
    }
}

#[test]
fn herdr_that_hangs_is_killed_and_reported_as_a_failure() {
    let fx = Fixture::new();
    common::stub_herdr(&fx.bin(), "exec /bin/sleep 60");
    let out = fx.run(&["ls"]);
    assert_eq!(listed(&out).len(), 3);
    assert!(stderr(&out).contains("timed out after 2s"), "{out:?}");
}

#[test]
fn herdr_is_not_asked_when_there_are_no_rows_to_label() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let commands: [&[&str]; 2] = [&["ls", "--repo", "qqxznomatch"], &["search", "qqxznomatch"]];
    for args in commands {
        assert_eq!(fx.run(args).status.code(), Some(0));
        assert!(!fx.herdr_ran_marker().exists(), "{args:?} must not run herdr");
    }
    fx.run(&["ls"]);
    assert!(fx.herdr_ran_marker().exists(), "the marker must detect a run");
}

#[test]
fn herdr_labels_match_between_search_and_the_resume_and_move_candidates() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let search = fx.run(&["search", "migrate"]);
    assert_eq!(stdout(&search).matches("\"herdr\"").count(), 2, "{search:?}");

    let target = fx.root().join("target");
    fs::create_dir_all(&target).unwrap();
    let commands: [&[&str]; 2] = [
        &["resume", "migrate"],
        &["move", "migrate", "--to", target.to_str().unwrap()],
    ];
    for args in commands {
        let out = fx.run(args);
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert_eq!(stdout(&out), stdout(&search), "{args:?}");
    }
}

#[test]
fn herdr_labels_match_between_ls_and_the_resume_recent_list() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let ls = fx.run(&["ls"]);
    assert_eq!(stdout(&ls).matches("\"herdr\"").count(), 2, "{ls:?}");
    let resume = fx.run(&["resume"]);
    assert_eq!(resume.status.code(), Some(1), "{resume:?}");
    assert_eq!(stdout(&resume), stdout(&ls));
}

/// The output of `clyde session <args> --no-reindex` on a pseudo-terminal, without color.
fn on_a_terminal(fx: &Fixture, args: &str) -> String {
    let script = which("script");
    let cmd = format!(
        "'{}' --db '{}' session {args} --no-reindex",
        env!("CARGO_BIN_EXE_clyde"),
        fx.root().join("sessions.db").display()
    );
    let out = Command::new(script)
        .args(["-qec", &cmd, "/dev/null"])
        .env("SHELL", "/bin/sh")
        .env("HOME", fx.root())
        .env("XDG_CONFIG_HOME", fx.root().join("xdg-config"))
        .env("XDG_DATA_HOME", fx.root().join("xdg-data"))
        .env("NO_COLOR", "1")
        .env("PATH", fx.bin())
        .output()
        .expect("util-linux script should run");
    assert!(out.status.success(), "{out:?}");
    stdout(&out).replace('\r', "")
}

fn which(tool: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(tool))
        .find(|candidate| Path::is_file(candidate))
        .unwrap_or_else(|| panic!("{tool} should be on PATH"))
}

#[test]
fn herdr_label_follows_the_location_on_a_terminal() {
    let fx = Fixture::new();
    fx.herdr_with_two_open();
    let first_lines = [
        format!("{SID_ALPHA}  alpha:main  Garden/roses\n"),
        format!("{SID_BRAVO}  bravo:main  Workshop/1\n"),
        format!("{SID_CLOSED}  closed:main\n"),
    ];
    for args in ["ls", "search migrate"] {
        let screen = on_a_terminal(&fx, args);
        for line in &first_lines {
            assert!(screen.contains(line.as_str()), "{args}: no {line:?} in {screen:?}");
        }
    }
    assert_eq!(on_a_terminal(&fx, "ls --herdr cellar"), "no sessions\n");
}
