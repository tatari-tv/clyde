//! Integration tests for the staging cutoff: `clyde session reindex` and `clyde session stage`
//! stage a session only once it is idle for Claude Code's `cleanupPeriodDays` less the margin.
//!
//! The real `clyde` binary against a hermetic `HOME` and XDG roots, so the user's `clyde.yml`,
//! `~/.claude/settings.json` and catalog never reach a test. Transcripts live at the default
//! `<HOME>/.claude/projects`, which both commands read without a `--projects-dir`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

use common::time::{TimestampExt, day_span};
use jiff::Timestamp;
use tempfile::TempDir;

const SID: &str = "abcd1111-7a3b-4a9c-93b1-6e2a90d1f042";

struct Fixture {
    tmp: TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().expect("tempdir"),
        }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    /// Set Claude Code's `cleanupPeriodDays` in `<HOME>/.claude/settings.json`.
    fn retention(&self, days: u64) {
        let dir = self.root().join(".claude");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.json"), format!(r#"{{"cleanupPeriodDays": {days}}}"#)).unwrap();
    }

    /// Set `cleanupPeriodDays` in the fixture's managed settings, which beat the user file.
    fn managed_retention(&self, days: u64) {
        let dir = self.root().join("etc-claude-code");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("managed-settings.json"),
            format!(r#"{{"cleanupPeriodDays": {days}}}"#),
        )
        .unwrap();
    }

    /// Seed one session at `<root>/work` whose last activity was `idle_days` ago.
    fn seed(&self, idle_days: i64) {
        self.seed_in("work", idle_days);
    }

    /// Seed the session at `<root>/<rel>`, last active `idle_days` ago.
    fn seed_in(&self, rel: &str, idle_days: i64) {
        let cwd = self.root().join(rel);
        fs::create_dir_all(&cwd).unwrap();
        let at = (Timestamp::now() - day_span(idle_days)).to_rfc3339();
        let project = self
            .root()
            .join(".claude/projects")
            .join(session::project::encode_dir(&cwd));
        fs::create_dir_all(&project).unwrap();
        let mut f = fs::File::create(project.join(format!("{SID}.jsonl"))).unwrap();
        let line = serde_json::json!({
            "type": "user", "cwd": cwd.to_string_lossy(), "timestamp": at,
            "message": {"content": "migrate the kubernetes ingress"},
        });
        writeln!(f, "{line}").unwrap();
    }

    fn clyde(&self, args: &[&str]) {
        let root = self.root();
        let out = Command::new(env!("CARGO_BIN_EXE_clyde"))
            .arg("--db")
            .arg(root.join("sessions.db"))
            .args(args)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", root.join("xdg-config"))
            .env("XDG_DATA_HOME", root.join("xdg-data"))
            .env("XDG_CACHE_HOME", root.join("xdg-cache"))
            .env("CLYDE_MANAGED_SETTINGS_DIR", root.join("etc-claude-code"))
            .env_remove("CLAUDE_CODE_PROJECT_DIR_NAME")
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(out.status.success(), "clyde {args:?} failed: {out:?}");
    }

    fn staged(&self) -> bool {
        self.root()
            .join("xdg-data/clyde/staged")
            .join(SID)
            .join(format!("{SID}.jsonl"))
            .is_file()
    }
}

#[test]
fn reindex_does_not_stage_a_session_far_from_a_long_retention_window() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.seed(30);

    fx.clyde(&["session", "reindex"]);
    assert!(!fx.staged(), "30d idle under 365d retention is not at risk");

    fx.clyde(&["session", "stage"]);
    assert!(!fx.staged(), "`session stage` defaults to the same cutoff as reindex");
}

#[test]
fn reindex_stages_a_session_inside_the_margin_of_a_long_retention_window() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.seed(360);

    fx.clyde(&["session", "reindex"]);
    assert!(fx.staged(), "360d idle under 365d retention is within the 7d margin");
}

#[test]
fn reindex_stages_at_23_days_under_the_default_retention() {
    let fx = Fixture::new();
    fx.seed(24);

    fx.clyde(&["session", "reindex"]);
    assert!(fx.staged(), "no settings file -> 30d default -> stage after 23d");
}

#[test]
fn an_explicit_dormant_after_still_overrides_the_cutoff() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.seed(30);
    fx.clyde(&["session", "reindex"]);
    assert!(!fx.staged());

    fx.clyde(&["session", "stage", "--dormant-after", "7d"]);
    assert!(
        fx.staged(),
        "an explicit --dormant-after beats the retention-derived default"
    );
}

#[test]
fn managed_retention_beats_the_user_file() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.managed_retention(30);
    fx.seed(30);

    fx.clyde(&["session", "reindex"]);
    assert!(
        fx.staged(),
        "managed 30d -> stage after 23d, whatever the user file says"
    );
}

#[test]
fn a_project_window_shorter_than_the_user_window_drives_staging() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.seed(30);
    let project = fx.root().join("work/.claude");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("settings.json"), r#"{"cleanupPeriodDays": 30}"#).unwrap();

    fx.clyde(&["session", "reindex"]);
    assert!(
        fx.staged(),
        "the session's own project sets 30d -> stage after 23d despite 365d user"
    );
}

#[test]
fn a_fresh_clone_with_no_sessions_still_shortens_the_window() {
    let fx = Fixture::new();
    fx.retention(365);
    fx.seed(30);
    let clone = fx.root().join("repos/acme/fresh/.claude");
    fs::create_dir_all(&clone).unwrap();
    fs::write(clone.join("settings.json"), r#"{"cleanupPeriodDays": 30}"#).unwrap();
    let config = fx.root().join("xdg-config/clyde");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("clyde.yml"),
        format!("repo-roots:\n  - {}\n", fx.root().join("repos").display()),
    )
    .unwrap();

    fx.clyde(&["session", "reindex"]);
    assert!(
        fx.staged(),
        "a clone under repo-roots sets 30d before any session runs there -> stage after 23d"
    );
}

#[test]
fn a_git_root_local_window_applies_to_a_session_in_a_subdirectory() {
    let fx = Fixture::new();
    fx.retention(365);
    let repo = fx.root().join("proj");
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::write(repo.join(".claude/settings.local.json"), r#"{"cleanupPeriodDays": 30}"#).unwrap();
    fx.seed_in("proj/pkg/api", 30);

    fx.clyde(&["session", "reindex"]);
    assert!(
        fx.staged(),
        "the git root's local 30d applies to a session in a subdirectory -> stage after 23d"
    );
}
