#![allow(clippy::unwrap_used)]

use super::*;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn write_settings(path: &Path, body: &str) -> std::path::PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    path.to_path_buf()
}

/// A managed dir and a user settings path under `root`, neither created.
fn retention_paths(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    (root.join("etc-claude-code"), root.join("home").join("settings.json"))
}

#[test]
fn retention_defaults_to_30_and_warns_when_no_file_sets_it() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"model":"opus"}"#);

    let r = resolve(&managed, &user, &[]);
    assert_eq!(r, Retention::Default);
    assert_eq!(r.days(), Some(30));
    assert!(r.needs_warning());
}

#[test]
fn retention_of_90_from_the_user_file_does_not_warn() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 90}"#);

    let r = resolve(&managed, &user, &[]);
    assert_eq!(r, Retention::Set { days: 90, file: user });
    assert!(!r.needs_warning());
}

#[test]
fn retention_below_90_warns() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 89}"#);

    let r = resolve(&managed, &user, &[]);
    assert_eq!(r.days(), Some(89));
    assert!(r.needs_warning());
}

#[test]
fn retention_from_the_managed_file_beats_the_user_file() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    let main = write_settings(&managed.join("managed-settings.json"), r#"{"cleanupPeriodDays": 14}"#);
    write_settings(&user, r#"{"cleanupPeriodDays": 90}"#);

    let r = resolve(&managed, &user, &[]);
    assert_eq!(r, Retention::Set { days: 14, file: main });
    assert!(r.needs_warning());
}

#[test]
fn retention_from_a_later_managed_drop_in_replaces_an_earlier_one() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&managed.join("managed-settings.json"), r#"{"cleanupPeriodDays": 120}"#);
    let d = managed.join("managed-settings.d");
    write_settings(&d.join("10-a.json"), r#"{"cleanupPeriodDays": 100}"#);
    let last = write_settings(&d.join("20-b.json"), r#"{"cleanupPeriodDays": 7}"#);
    write_settings(&d.join("30-c.json"), r#"{"model":"opus"}"#);
    // Ignored by Claude Code: hidden, and not `.json`.
    write_settings(&d.join(".99-hidden.json"), r#"{"cleanupPeriodDays": 365}"#);
    write_settings(&d.join("99-notes.txt"), r#"{"cleanupPeriodDays": 365}"#);
    write_settings(&user, r#"{"cleanupPeriodDays": 90}"#);

    let r = resolve(&managed, &user, &[]);
    assert_eq!(r, Retention::Set { days: 7, file: last });
    assert!(r.needs_warning());
}

#[test]
fn retention_that_is_not_a_whole_number_of_at_least_one_is_invalid_and_warns() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    for raw in [r#"0"#, r#""90""#, r#"-5"#, r#"1.5"#] {
        write_settings(&user, &format!(r#"{{"cleanupPeriodDays": {raw}}}"#));
        let r = resolve(&managed, &user, &[]);
        assert_eq!(
            r,
            Retention::Invalid {
                raw: raw.to_string(),
                file: user.clone()
            },
            "raw={raw}"
        );
        assert!(r.needs_warning(), "raw={raw}");
    }
}

#[test]
fn an_unparseable_managed_file_is_reported_not_skipped_for_the_user_value() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    let broken = write_settings(&managed.join("managed-settings.json"), "{not json");
    write_settings(&user, r#"{"cleanupPeriodDays": 120}"#);

    let r = resolve(&managed, &user, &[]);
    assert!(
        matches!(&r, Retention::Unreadable { file, .. } if *file == broken),
        "got {r:?}"
    );
    assert_eq!(r.days(), None);
    assert!(r.needs_warning());
}

#[test]
fn an_unparseable_managed_drop_in_is_reported() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&managed.join("managed-settings.json"), r#"{"cleanupPeriodDays": 120}"#);
    let broken = write_settings(&managed.join("managed-settings.d").join("10-x.json"), "[1, 2]");

    let r = resolve(&managed, &user, &[]);
    assert!(
        matches!(&r, Retention::Unreadable { file, .. } if *file == broken),
        "got {r:?}"
    );
}

#[test]
fn an_unparseable_user_file_is_reported() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, "{not json");

    let r = resolve(&managed, &user, &[]);
    assert!(
        matches!(&r, Retention::Unreadable { file, .. } if *file == user),
        "got {r:?}"
    );
    assert!(r.needs_warning());
}

fn set(days: u64) -> Retention {
    Retention::Set {
        days,
        file: "settings.json".into(),
    }
}

#[test]
fn staging_starts_a_margin_before_the_retention_window() {
    assert_eq!(set(365).stage_after_days(), 358);
    assert_eq!(set(90).stage_after_days(), 83);
    assert_eq!(Retention::Default.stage_after_days(), 23, "Claude Code's 30d default");
}

#[test]
fn a_window_at_or_under_the_margin_stages_after_one_day() {
    for (days, want) in [(1, 1), (7, 1), (8, 1), (10, 3)] {
        assert_eq!(set(days).stage_after_days(), want, "days={days}");
    }
}

#[test]
fn an_unknown_window_falls_back_to_seven_days() {
    let invalid = Retention::Invalid {
        raw: "0".into(),
        file: "settings.json".into(),
    };
    let unreadable = Retention::Unreadable {
        file: "settings.json".into(),
        reason: "not json".into(),
    };
    assert_eq!(invalid.stage_after_days(), FALLBACK_STAGE_AFTER_DAYS);
    assert_eq!(unreadable.stage_after_days(), FALLBACK_STAGE_AFTER_DAYS);
}

#[test]
fn stage_cutoff_is_now_less_the_stage_after_span() {
    let now = DateTime::parse_from_rfc3339("2026-12-07T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let want = DateTime::parse_from_rfc3339("2025-12-14T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(set(365).stage_cutoff(now), want);
}

#[test]
fn a_window_too_large_for_chrono_stages_nothing() {
    let now = Utc::now();
    assert_eq!(set(u64::MAX).stage_cutoff(now), DateTime::<Utc>::MIN_UTC);
}

/// A project dir under `root` whose `.claude/<file>` sets `body`.
fn project(root: &Path, name: &str, file: &str, body: &str) -> std::path::PathBuf {
    let dir = root.join(name);
    write_settings(&dir.join(".claude").join(file), body);
    dir
}

#[test]
fn a_project_window_shorter_than_the_user_window_wins() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 365}"#);
    let short = project(dir.path(), "short", "settings.json", r#"{"cleanupPeriodDays": 14}"#);
    let long = project(dir.path(), "long", "settings.json", r#"{"cleanupPeriodDays": 400}"#);
    let unset = project(dir.path(), "unset", "settings.json", r#"{"model":"opus"}"#);
    let missing = dir.path().join("gone");

    let r = resolve(&managed, &user, &[long, short.clone(), unset, missing]);
    assert_eq!(
        r,
        Retention::Set {
            days: 14,
            file: short.join(".claude").join("settings.json")
        }
    );
}

#[test]
fn a_project_window_never_lengthens_the_user_window() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 90}"#);
    let long = project(dir.path(), "long", "settings.json", r#"{"cleanupPeriodDays": 400}"#);

    let r = resolve(&managed, &user, &[long]);
    assert_eq!(r, Retention::Set { days: 90, file: user });
}

#[test]
fn a_project_local_file_beats_its_shared_file() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 365}"#);
    let p = project(dir.path(), "p", "settings.json", r#"{"cleanupPeriodDays": 14}"#);
    let local = write_settings(
        &p.join(".claude").join("settings.local.json"),
        r#"{"cleanupPeriodDays": 60}"#,
    );

    let r = resolve(&managed, &user, &[p]);
    assert_eq!(r, Retention::Set { days: 60, file: local });
}

#[test]
fn managed_retention_ignores_project_windows() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    let main = write_settings(&managed.join("managed-settings.json"), r#"{"cleanupPeriodDays": 120}"#);
    let short = project(dir.path(), "short", "settings.json", r#"{"cleanupPeriodDays": 14}"#);

    let r = resolve(&managed, &user, &[short]);
    assert_eq!(r, Retention::Set { days: 120, file: main });
}

#[test]
fn a_broken_project_file_makes_the_window_unknown() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 365}"#);
    let broken = project(dir.path(), "broken", "settings.json", "{not json");
    let short = project(dir.path(), "short", "settings.json", r#"{"cleanupPeriodDays": 14}"#);

    let r = resolve(&managed, &user, &[broken.clone(), short]);
    assert!(
        matches!(&r, Retention::Unreadable { file, .. } if *file == broken.join(".claude").join("settings.json")),
        "got {r:?}"
    );
    assert_eq!(r.stage_after_days(), FALLBACK_STAGE_AFTER_DAYS);
}

#[test]
fn an_empty_settings_file_sets_nothing() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 365}"#);
    let empty = project(dir.path(), "empty", "settings.json", "");

    let r = resolve(&managed, &user, &[empty]);
    assert_eq!(r, Retention::Set { days: 365, file: user });
}

#[test]
fn clone_dirs_lists_org_repo_dirs_under_each_root() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repos");
    fs::create_dir_all(root.join("acme").join("api")).unwrap();
    fs::create_dir_all(root.join("acme").join("web").join("src")).unwrap();
    fs::create_dir_all(root.join("me").join("dots")).unwrap();
    fs::write(root.join("acme").join("notes.txt"), "not a dir").unwrap();

    let got = clone_dirs(&[root.clone(), dir.path().join("missing")]);
    assert_eq!(
        got,
        vec![
            root.join("acme").join("api"),
            root.join("acme").join("web"),
            root.join("me").join("dots"),
        ]
    );
}

#[test]
fn settings_dirs_climb_to_the_git_root_and_no_further() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("repo");
    let deep = root.join("pkg").join("api");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    let loose = dir.path().join("loose");
    fs::create_dir_all(&loose).unwrap();

    let got = settings_dirs([deep.clone(), loose.clone()]);
    assert_eq!(got, vec![loose, root.clone(), root.join("pkg"), deep]);
}

#[test]
fn settings_dirs_treat_a_worktree_git_file_as_the_root() {
    let dir = TempDir::new().unwrap();
    let wt = dir.path().join("wt");
    let sub = wt.join("src");
    fs::create_dir_all(&sub).unwrap();
    fs::write(wt.join(".git"), "gitdir: /elsewhere\n").unwrap();

    assert_eq!(settings_dirs([sub.clone()]), vec![wt, sub]);
}

#[test]
fn a_broken_file_never_hides_a_known_window_shorter_than_the_fallback() {
    let dir = TempDir::new().unwrap();
    let (managed, user) = retention_paths(dir.path());
    write_settings(&user, r#"{"cleanupPeriodDays": 365}"#);
    let broken = project(dir.path(), "broken", "settings.json", "{not json");
    let tiny = project(dir.path(), "tiny", "settings.local.json", r#"{"cleanupPeriodDays": 3}"#);

    for order in [[broken.clone(), tiny.clone()], [tiny.clone(), broken.clone()]] {
        let r = resolve(&managed, &user, &order);
        assert_eq!(
            r,
            Retention::Set {
                days: 3,
                file: tiny.join(".claude").join("settings.local.json")
            }
        );
        assert_eq!(r.stage_after_days(), 1);
    }
}
