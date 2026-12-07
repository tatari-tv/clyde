//! Integration tests for `clyde session move <query...> --to <dir>`.
//!
//! The `tests/resume.rs` shape: the real `clyde` binary against a catalog seeded with `session
//! reindex --projects-dir`, a stub `claude` first on `PATH` that prints its cwd, and `--db`. On top of
//! that, the whole claude dir lives in the tempdir (`<tmp>/claude/{projects,sessions}`) and `HOME` and
//! the XDG roots point into it, so the user's real `clyde.yml` and catalog never reach a test.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

const SID_ALPHA: &str = "abcd1111-7a3b-4a9c-93b1-6e2a90d1f042";
const SID_BRAVO: &str = "abcd2222-1e22-4f5a-b91c-1234567890ab";
const SID_OTHER: &str = "fe0f3333-1e22-4f5a-b91c-1234567890ab";

const STUB_MARKER: &str = "STUB-CLAUDE";

struct Fixture {
    tmp: TempDir,
    projects: PathBuf,
    sessions_dir: PathBuf,
    db_path: PathBuf,
    stub_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path().canonicalize().unwrap();
        let claude = root.join("claude");
        let projects = claude.join("projects");
        let sessions_dir = claude.join("sessions");
        fs::create_dir_all(&projects).unwrap();
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::create_dir_all(root.join("repos")).unwrap();
        let stub_dir = root.join("bin");
        fs::create_dir_all(&stub_dir).unwrap();
        let stub = stub_dir.join("claude");
        fs::write(
            &stub,
            format!("#!/bin/sh\necho \"{STUB_MARKER} cwd=$(pwd -P)\"\necho \"{STUB_MARKER} args=$*\"\n"),
        )
        .unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            db_path: root.join("sessions.db"),
            tmp,
            projects,
            sessions_dir,
            stub_dir,
        }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    /// A real directory under the tempdir, canonical.
    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.root().join(rel);
        fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn project_dir(&self, cwd: &Path) -> PathBuf {
        self.projects.join(session::project::encode_dir(cwd))
    }

    /// Seed one session: a parent transcript with a self-reference, a subagent transcript, and a
    /// tool-results file.
    fn seed(&self, id: &str, cwd: &Path, prompt: &str) {
        let project = self.project_dir(cwd);
        let tree = project.join(id);
        let self_ref = format!("{}/tool-results/out.txt", tree.display());
        let lines = [
            serde_json::json!({
                "type": "user", "cwd": cwd.to_string_lossy(), "gitBranch": "main",
                "timestamp": "2026-10-20T10:00:00Z", "message": {"content": prompt},
            }),
            serde_json::json!({
                "type": "user", "cwd": cwd.to_string_lossy(),
                "timestamp": "2026-10-20T10:01:00Z", "message": {"content": format!("see {self_ref}")},
            }),
            serde_json::json!({"type": "ai-title", "aiTitle": prompt, "sessionId": id}),
        ];
        write_lines(&project.join(format!("{id}.jsonl")), &lines);
        write_lines(
            &tree.join("subagents").join("agent-1.jsonl"),
            &[serde_json::json!({
                "type": "user", "cwd": cwd.to_string_lossy(),
                "timestamp": "2026-10-20T10:02:00Z", "message": {"content": "sub"},
            })],
        );
        fs::create_dir_all(tree.join("tool-results")).unwrap();
        fs::write(tree.join("tool-results").join("out.txt"), "tool output\n").unwrap();
    }

    fn clyde(&self) -> std::process::Command {
        let root = self.root();
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_clyde"));
        cmd.arg("--db")
            .arg(&self.db_path)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("xdg-config"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("XDG_CACHE_HOME", root.join("xdg-cache"))
            .env("PATH", self.path_env())
            .env_remove("CLAUDE_CODE_PROJECT_DIR_NAME")
            .current_dir(&root);
        cmd
    }

    fn reindex_output(&self) -> Output {
        self.clyde()
            .args(["session", "reindex", "--projects-dir"])
            .arg(&self.projects)
            .output()
            .unwrap()
    }

    fn reindex(&self) {
        let out = self.reindex_output();
        assert!(out.status.success(), "reindex failed: {out:?}");
    }

    fn write_config(&self, yaml: &str) {
        let dir = self.root().join("xdg-config/clyde");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("clyde.yml"), yaml).unwrap();
    }

    fn staged_path(&self, id: &str) -> Option<String> {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row("SELECT staged_path FROM sessions WHERE session_id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn path_env(&self) -> std::ffi::OsString {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut dirs = vec![self.stub_dir.clone()];
        dirs.extend(std::env::split_paths(&path));
        std::env::join_paths(dirs).unwrap()
    }

    fn mv(&self, query: &[&str], to: &Path) -> Output {
        self.clyde()
            .args(["session", "move"])
            .args(query)
            .arg("--to")
            .arg(to)
            .arg("--no-reindex")
            .output()
            .unwrap()
    }

    fn resume(&self, id: &str) -> Output {
        self.clyde()
            .args(["session", "resume", id, "--no-reindex"])
            .output()
            .unwrap()
    }

    /// The catalog row and the source project dir's bytes, to compare after a refusal.
    fn snapshot(&self, id: &str, source: &Path) -> Snapshot {
        (self.row(id), tree(source))
    }

    /// `(cwd, project_dir, transcript_path)` straight from the catalog.
    fn row(&self, id: &str) -> (String, String, String) {
        let conn = rusqlite::Connection::open(&self.db_path).unwrap();
        conn.query_row(
            "SELECT cwd, project_dir, transcript_path FROM sessions WHERE session_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }
}

fn write_lines(path: &Path, lines: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = fs::File::create(path).unwrap();
    for line in lines {
        writeln!(f, "{line}").unwrap();
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Every file under `dir` with its bytes, sorted, so two snapshots compare equal iff the tree is
/// byte-identical.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    if dir.exists() {
        walk(dir, dir, &mut out);
    }
    out.sort();
    out
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(root, &path, out);
        } else {
            out.push((path.strip_prefix(root).unwrap().to_path_buf(), fs::read(&path).unwrap()));
        }
    }
}

type Snapshot = ((String, String, String), Vec<(PathBuf, Vec<u8>)>);

fn assert_refused_unchanged(fx: &Fixture, out: &Output, id: &str, source: &Path, before: &Snapshot) {
    assert_eq!(out.status.code(), Some(1), "refusal must exit 1: {out:?}");
    assert!(stdout(out).is_empty(), "a refusal prints no success line: {out:?}");
    assert_eq!(&fx.row(id), &before.0, "catalog row must be unchanged");
    assert_eq!(tree(source), before.1, "source tree must be byte-identical");
}

#[test]
fn move_then_resume_runs_in_the_target() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let src_project = fx.project_dir(&src);
    let old_tree = tree(&src_project);
    assert!(!old_tree.is_empty());

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(out.status.code(), Some(0), "move should succeed: {out:?}");
    assert_eq!(
        stdout(&out).trim(),
        format!("moved {SID_ALPHA} {} -> {}", src.display(), dst.display())
    );

    // Source holds no `<id>.jsonl` and no `<id>/`; the target holds both.
    assert!(!src_project.join(format!("{SID_ALPHA}.jsonl")).exists());
    assert!(!src_project.join(SID_ALPHA).exists());
    let dst_project = fx.project_dir(&dst);
    assert!(dst_project.join(format!("{SID_ALPHA}.jsonl")).is_file());
    assert!(dst_project.join(SID_ALPHA).join("subagents/agent-1.jsonl").is_file());
    assert_eq!(
        fs::read(dst_project.join(SID_ALPHA).join("tool-results/out.txt")).unwrap(),
        b"tool output\n"
    );

    // The transcript's primary cwd and self-reference follow the move.
    let moved = fs::read_to_string(dst_project.join(format!("{SID_ALPHA}.jsonl"))).unwrap();
    assert!(moved.contains(&dst.display().to_string()));
    assert!(
        !moved.contains(&src_project.display().to_string()),
        "old self-reference left: {moved}"
    );
    assert!(moved.contains(&format!("{}/{SID_ALPHA}/tool-results/out.txt", dst_project.display())));

    let (cwd, project_dir, transcript) = fx.row(SID_ALPHA);
    assert_eq!(cwd, dst.display().to_string());
    assert_eq!(project_dir, dst_project.display().to_string());
    assert_eq!(
        transcript,
        dst_project.join(format!("{SID_ALPHA}.jsonl")).display().to_string()
    );

    let resumed = fx.resume(SID_ALPHA);
    assert!(resumed.status.success(), "resume should exec the stub: {resumed:?}");
    assert!(
        stdout(&resumed).contains(&format!("{STUB_MARKER} cwd={}", dst.display())),
        "stub must run in the target: {}",
        stdout(&resumed)
    );
}

#[test]
fn live_session_registry_entry_refuses_and_changes_nothing() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    fs::write(
        fx.sessions_dir.join(format!("{}.json", std::process::id())),
        format!(r#"{{"pid":{},"sessionId":"{SID_ALPHA}"}}"#, std::process::id()),
    )
    .unwrap();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("session is live"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
    assert!(
        !fx.project_dir(&dst).exists(),
        "a refusal must not create the target project dir"
    );
}

#[test]
fn ambiguous_id_prefix_exits_1_without_searching() {
    let fx = Fixture::new();
    let a = fx.dir("work/alpha");
    let b = fx.dir("work/bravo");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &a, "migrate the kubernetes ingress");
    fx.seed(SID_BRAVO, &b, "migrate the terraform state");
    fx.reindex();
    let before = (fx.row(SID_ALPHA), fx.row(SID_BRAVO));

    let out = fx.mv(&["abcd"], &dst);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("ambiguous"), "{out:?}");
    assert!(stdout(&out).is_empty(), "no search hits may be printed: {out:?}");
    assert_eq!((fx.row(SID_ALPHA), fx.row(SID_BRAVO)), before);
    assert!(fx.project_dir(&a).join(format!("{SID_ALPHA}.jsonl")).is_file());
}

#[test]
fn unmatched_id_shaped_arg_does_not_fall_through_to_text_search() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    // `facade` is hex-shaped; it is also a body word of this session, so a search would find it.
    fx.seed(SID_ALPHA, &src, "migrate the facade service");
    fx.reindex();
    let before = fx.row(SID_ALPHA);

    let out = fx.mv(&["facade"], &dst);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stderr(&out).contains("no session matches"), "{out:?}");
    assert_eq!(fx.row(SID_ALPHA), before);
}

/// A destructive verb never auto-picks by body text: one AND hit, which `resume` would select, is
/// printed as a candidate and exits 1 without a TTY (stdin is not a terminal under `output()`).
///
/// BITES: let `move` resolve with `AutoPick::IdOrText` and this moves the session, exit 0.
#[test]
fn single_text_hit_without_a_tty_prints_the_candidate_and_exits_1() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&["kubernetes", "ingress"], &dst);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        stdout(&out).contains(&SID_ALPHA[..8]),
        "the candidate must be printed: {out:?}"
    );
    assert!(stderr(&out).contains("1 session matches; pass an id"), "{out:?}");
    assert_eq!(fx.row(SID_ALPHA), before.0, "catalog row must be unchanged");
    assert_eq!(
        tree(&fx.project_dir(&src)),
        before.1,
        "source tree must be byte-identical"
    );
    assert!(!fx.project_dir(&dst).exists(), "nothing may be written at the target");
}

#[test]
fn occupied_destination_refuses_and_changes_nothing() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let occupied = fx.project_dir(&dst);
    fs::create_dir_all(&occupied).unwrap();
    fs::write(occupied.join(format!("{SID_ALPHA}.jsonl")), "squatter\n").unwrap();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("already exists"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
    assert_eq!(
        fs::read(occupied.join(format!("{SID_ALPHA}.jsonl"))).unwrap(),
        b"squatter\n"
    );
}

#[test]
fn occupied_destination_tree_dir_refuses() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    fs::create_dir_all(fx.project_dir(&dst).join(SID_ALPHA)).unwrap();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("already exists"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
}

#[test]
fn cross_scope_move_refuses_and_changes_nothing() {
    let fx = Fixture::new();
    // The default repo root is `$HOME/repos`: `tatari-tv/*` is work, any other owner is personal.
    let src = fx.dir("repos/tatari-tv/proj");
    let dst = fx.dir("repos/scottidler/proj");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("cross-scope"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);

    // The same-scope sibling is allowed.
    let sibling = fx.dir("repos/tatari-tv/other");
    let ok = fx.mv(&[SID_ALPHA], &sibling);
    assert_eq!(ok.status.code(), Some(0), "work -> work must move: {ok:?}");
}

#[test]
fn moving_to_the_current_cwd_is_a_noop_exit_0() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.row(SID_ALPHA);

    let out = fx.mv(&[SID_ALPHA], &src);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).trim(), format!("already in {}", src.display()));
    assert_eq!(fx.row(SID_ALPHA), before);
}

/// The recorded cwd is a symlink whose name encodes like its own target: moving to the target is
/// "already there", not a collision, because the canonical paths match.
///
/// BITES: require both the literal and the canonical comparison (`||` -> `&&`) and this refuses
/// as an encoding collision.
#[test]
fn moving_to_the_physical_path_of_a_symlinked_cwd_is_a_noop_exit_0() {
    let fx = Fixture::new();
    let dst = fx.dir("link/a/b");
    let src = fx.root().join("link/a-b");
    std::os::unix::fs::symlink(&dst, &src).unwrap();
    assert_eq!(session::project::encode_dir(&src), session::project::encode_dir(&dst));
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.row(SID_ALPHA);

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(stdout(&out).trim(), format!("already in {}", dst.display()));
    assert_eq!(fx.row(SID_ALPHA), before);
}

#[test]
fn encoding_collision_with_a_different_cwd_refuses() {
    let fx = Fixture::new();
    // `work/a-b` and `work/a/b` encode to the same project dir name suffix, but only when the
    // whole paths collide: build two dirs whose full paths differ in one separator.
    let src = fx.dir("coll/a-b");
    let dst = fx.dir("coll/a/b");
    assert_eq!(session::project::encode_dir(&src), session::project::encode_dir(&dst));
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("encode to the same project dir"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
}

#[test]
fn project_dir_name_env_refuses() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx
        .clyde()
        .args(["session", "move", SID_ALPHA, "--no-reindex", "--to"])
        .arg(&dst)
        .env("CLAUDE_CODE_PROJECT_DIR_NAME", "custom")
        .output()
        .unwrap();
    assert!(stderr(&out).contains("CLAUDE_CODE_PROJECT_DIR_NAME"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
}

#[test]
fn missing_sessions_registry_dir_refuses() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    fs::remove_dir(&fx.sessions_dir).unwrap();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(stderr(&out).contains("cannot check for a running session"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
}

#[test]
fn nonexistent_target_refuses() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let out = fx.mv(&[SID_ALPHA], &fx.root().join("work/does-not-exist"));
    assert!(stderr(&out).contains("not an existing directory"), "{out:?}");
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
}

#[test]
fn target_through_a_symlink_is_canonicalized() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    let link = fx.root().join("link");
    std::os::unix::fs::symlink(&dst, &link).unwrap();
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();

    let out = fx.mv(&[SID_ALPHA], &link);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(fx.row(SID_ALPHA).0, dst.display().to_string());
    assert!(fx.project_dir(&dst).join(format!("{SID_ALPHA}.jsonl")).is_file());
}

#[test]
fn stage_on_reindex_false_skips_staging() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    let old = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::options()
        .write(true)
        .open(fx.project_dir(&src).join(format!("{SID_ALPHA}.jsonl")))
        .unwrap()
        .set_modified(old)
        .unwrap();
    fx.write_config(&format!(
        "stage-on-reindex: false\nprojects-dir: {}\n",
        fx.projects.display()
    ));
    let staged_dir = fx.root().join("xdg-data/clyde/staged").join(SID_ALPHA);

    let out = fx.reindex_output();
    assert!(out.status.success(), "reindex failed: {out:?}");
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(json["staging"].is_null(), "skipped staging must be null: {json}");
    assert_eq!(fx.staged_path(SID_ALPHA), None, "the live row must exist, unstaged");
    assert!(!staged_dir.exists());

    let out = fx.clyde().args(["session", "stage"]).output().unwrap();
    assert!(out.status.success(), "session stage failed: {out:?}");
    assert!(
        staged_dir.is_dir(),
        "the session was eligible, and `session stage` must still stage it"
    );
}

#[test]
fn stage_on_reindex_false_keeps_an_existing_staged_copy() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    let old = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::options()
        .write(true)
        .open(fx.project_dir(&src).join(format!("{SID_ALPHA}.jsonl")))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let staged = fx
        .root()
        .join("xdg-data/clyde/staged")
        .join(SID_ALPHA)
        .join(format!("{SID_ALPHA}.jsonl"));
    fx.reindex();
    assert!(staged.is_file(), "default reindex must stage the dormant session");

    fx.write_config(&format!(
        "stage-on-reindex: false\nprojects-dir: {}\n",
        fx.projects.display()
    ));
    let out = fx.reindex_output();
    assert!(out.status.success(), "reindex failed: {out:?}");
    assert!(staged.is_file(), "turning staging off must not delete a staged copy");
}

#[test]
fn staged_copy_is_refreshed_with_the_moved_transcript() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    let old = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::options()
        .write(true)
        .open(fx.project_dir(&src).join(format!("{SID_ALPHA}.jsonl")))
        .unwrap()
        .set_modified(old)
        .unwrap();
    fx.reindex();
    let staged = fx
        .root()
        .join("xdg-data/clyde/staged")
        .join(SID_ALPHA)
        .join(format!("{SID_ALPHA}.jsonl"));
    assert!(staged.is_file(), "the dormant session should be staged by reindex");
    assert!(
        fs::read_to_string(&staged)
            .unwrap()
            .contains(&src.display().to_string())
    );

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let refreshed = fs::read_to_string(&staged).unwrap();
    assert!(
        refreshed.contains(&dst.display().to_string()),
        "staged copy not refreshed: {refreshed}"
    );
    assert!(!refreshed.contains(&format!("\"cwd\":\"{}\"", src.display())));
}

/// Step 7 warns, naming the path, when the catalog names a staged copy that is gone: a refresh
/// that silently skipped would leave the operator believing the staged copy follows the move.
///
/// BITES: return early on a missing staged dir without the warning and the stderr check fails.
#[test]
fn missing_staged_copy_warns_naming_the_path() {
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    let old = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::options()
        .write(true)
        .open(fx.project_dir(&src).join(format!("{SID_ALPHA}.jsonl")))
        .unwrap()
        .set_modified(old)
        .unwrap();
    fx.reindex();
    let staged_dir = fx.root().join("xdg-data/clyde/staged").join(SID_ALPHA);
    assert!(staged_dir.is_dir(), "the dormant session should be staged by reindex");
    fs::remove_dir_all(&staged_dir).unwrap();

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(out.status.code(), Some(0), "the move itself succeeds: {out:?}");
    let err = stderr(&out);
    assert!(err.contains("staged copy"), "{err}");
    assert!(err.contains(&staged_dir.display().to_string()), "{err}");
}

#[test]
fn unrelated_session_is_untouched() {
    let fx = Fixture::new();
    let a = fx.dir("work/alpha");
    let b = fx.dir("work/other");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &a, "migrate the kubernetes ingress");
    fx.seed(SID_OTHER, &b, "tune the terraform state");
    fx.reindex();
    let other_before = (fx.row(SID_OTHER), tree(&fx.project_dir(&b)));

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!((fx.row(SID_OTHER), tree(&fx.project_dir(&b))), other_before);
}

/// A second move of the same session while one holds the per-session move lock refuses and
/// changes nothing.
///
/// The lock is held by a `flock(1)` child, never by this test process: a `flock` lives on the open
/// file description, and sibling tests here fork children constantly, so a descriptor this process
/// opened could stay duplicated (and the lock held) for a moment after it closed. The child's
/// release is deterministic: EOF on its stdin ends it, and `wait` returns once both its fds are gone.
///
/// BITES: drop `lock_for_move` from `cmd_move` and this move succeeds.
#[test]
fn concurrent_move_of_the_same_session_refuses_and_changes_nothing() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let fx = Fixture::new();
    let src = fx.dir("work/alpha");
    let dst = fx.dir("work/target");
    fx.seed(SID_ALPHA, &src, "migrate the kubernetes ingress");
    fx.reindex();
    let before = fx.snapshot(SID_ALPHA, &fx.project_dir(&src));

    let lock_dir = fx.db_path.parent().unwrap().join("move-locks");
    fs::create_dir_all(&lock_dir).unwrap();
    let mut holder = Command::new("flock")
        .arg("-n")
        .arg(lock_dir.join(format!("{SID_ALPHA}.lock")))
        .args(["-c", "echo held; read _ || true"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("flock(1) from util-linux");
    let mut line = String::new();
    BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "held", "the flock child could not take the move lock");

    let out = fx.mv(&[SID_ALPHA], &dst);
    assert!(
        stderr(&out).contains(&format!("another move or a reindex of {SID_ALPHA} is running")),
        "{out:?}"
    );
    assert_refused_unchanged(&fx, &out, SID_ALPHA, &fx.project_dir(&src), &before);
    assert!(
        tree(&fx.project_dir(&dst)).is_empty(),
        "nothing may land at the destination"
    );

    drop(holder.stdin.take());
    assert!(holder.wait().unwrap().success());
    let ok = fx.mv(&[SID_ALPHA], &dst);
    assert_eq!(ok.status.code(), Some(0), "the move runs once the lock is free: {ok:?}");
}
