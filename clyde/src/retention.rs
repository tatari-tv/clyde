//! Claude Code's transcript retention (`cleanupPeriodDays`), and the staging cutoff it implies.
//! `doctor` reports the window; the reindex sweep and `clyde session stage` stage a session only once
//! it is close enough to that window to be at risk.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use log::debug;

/// Days of slack between staging a session and Claude Code reaping it. The reindex timer fires
/// every 6h, but a laptop can stay shut for days; a week absorbs that.
pub const STAGE_MARGIN_DAYS: u64 = 7;

/// Idle days before staging when retention is unknown (`Invalid`/`Unreadable`): the fixed cutoff
/// staging used before it read retention. An unknown window fails toward staging, never away.
pub const FALLBACK_STAGE_AFTER_DAYS: u64 = 7;

/// Overrides where clyde looks for Claude Code's managed settings (default `/etc/claude-code`).
/// It lets a hermetic test, or a host whose managed settings live elsewhere, choose the directory.
pub const MANAGED_SETTINGS_DIR_ENV: &str = "CLYDE_MANAGED_SETTINGS_DIR";

/// The shortest retention window on the machine (see [`resolve`]): managed settings
/// (`$CLYDE_MANAGED_SETTINGS_DIR`, else `/etc/claude-code`), else the shortest of
/// `<home>/.claude/settings.json` and every project in `projects`, else Claude Code's default.
pub fn effective(home: &Path, projects: &[PathBuf]) -> Retention {
    let managed = std::env::var_os(MANAGED_SETTINGS_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(MANAGED_SETTINGS_DIR));
    resolve(&managed, &home.join(".claude").join("settings.json"), projects)
}

/// Every `<root>/<org>/<repo>` clone under `roots` (clyde's `repo-roots` layout). A fresh clone
/// whose `.claude/settings.json` sets a short window counts before its first session is cataloged,
/// so Claude Code's sweep from that clone's first session cannot beat staging to sessions it reaps.
pub fn clone_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    fn subdirs(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    }
    let mut dirs: Vec<PathBuf> = roots
        .iter()
        .flat_map(|root| subdirs(root))
        .flat_map(|org| subdirs(&org))
        .collect();
    dirs.sort();
    dirs.dedup();
    debug!("clone_dirs: {} clone dirs under {} root(s)", dirs.len(), roots.len());
    dirs
}

/// Every dir whose settings feed the window, the ONE gathering staging and `doctor` share: the
/// catalog's session dirs and every clone under `repo_roots`, widened by [`settings_dirs`]. `Err`
/// when the catalog cannot be read; the caller must then treat the window as unknown, since an
/// unlisted project could hold the shortest one.
pub fn project_dirs(db: &sessions::Db, repo_roots: &[PathBuf]) -> eyre::Result<Vec<PathBuf>> {
    let mut dirs = db.project_dirs()?;
    dirs.extend(clone_dirs(repo_roots));
    Ok(settings_dirs(dirs))
}

/// Each dir plus its ancestors up to its git root (the nearest ancestor holding `.git`, a dir or a
/// worktree's file). Claude Code reads `.claude/settings.local.json` from the git root even for a
/// session started in a subdirectory. Reading both settings files at every level in between can
/// only shorten the window, which fails toward staging.
pub fn settings_dirs(dirs: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    for dir in dirs {
        match dir.ancestors().find(|a| a.join(".git").exists()) {
            Some(root) => {
                for level in dir.ancestors() {
                    out.insert(level.to_path_buf());
                    if level == root {
                        break;
                    }
                }
            }
            None => {
                out.insert(dir);
            }
        }
    }
    out.into_iter().collect()
}

/// The staging cutoff when retention cannot be resolved at all (no home dir to read settings
/// from): idle [`FALLBACK_STAGE_AFTER_DAYS`], the same as an unreadable settings file.
pub fn fallback_cutoff(now: DateTime<Utc>) -> DateTime<Utc> {
    cutoff_after(FALLBACK_STAGE_AFTER_DAYS, now)
}

/// `now` less `days`. A span too large for `chrono` is one Claude Code never reaps, so nothing is
/// staged.
fn cutoff_after(days: u64, now: DateTime<Utc>) -> DateTime<Utc> {
    i64::try_from(days)
        .ok()
        .and_then(chrono::Duration::try_days)
        .and_then(|span| now.checked_sub_signed(span))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// The `cleanupPeriodDays` floor `doctor` recommends. Claude Code's default is 30.
pub const RECOMMENDED_CLEANUP_PERIOD_DAYS: u64 = 90;

/// Claude Code's default `cleanupPeriodDays` when no settings file sets it.
pub const DEFAULT_CLEANUP_PERIOD_DAYS: u64 = 30;

/// Linux/WSL system directory for file-based managed settings. Managed keys beat every
/// user/project file.
const MANAGED_SETTINGS_DIR: &str = "/etc/claude-code";

/// Where the effective `cleanupPeriodDays` came from, and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Retention {
    /// Set to a valid whole number of days in this file.
    Set { days: u64, file: PathBuf },
    /// No file checked sets it, so Claude Code uses its default.
    Default,
    /// The key is present but not a whole number >= 1; Claude Code's handling is undefined here.
    Invalid { raw: String, file: PathBuf },
    /// The file exists but is not a readable JSON object. Claude Code refuses to start on such a
    /// managed file, so no value below it is effective; reporting a fallback would be a lie.
    Unreadable { file: PathBuf, reason: String },
}

impl Retention {
    /// The effective days, if known.
    pub fn days(&self) -> Option<u64> {
        match self {
            Retention::Set { days, .. } => Some(*days),
            Retention::Default => Some(DEFAULT_CLEANUP_PERIOD_DAYS),
            Retention::Invalid { .. } | Retention::Unreadable { .. } => None,
        }
    }

    /// True when the window is shorter than [`RECOMMENDED_CLEANUP_PERIOD_DAYS`] or unknowable.
    pub fn needs_warning(&self) -> bool {
        self.days().is_none_or(|d| d < RECOMMENDED_CLEANUP_PERIOD_DAYS)
    }
}

/// Resolve the shortest `cleanupPeriodDays` in force anywhere on the machine: the managed tier
/// under `managed_dir` if any of its files sets the key (it beats every other file), else the
/// shortest of `user` and each project's own window.
///
/// Projects count because Claude Code accepts the key in any settings file and ranks project files
/// (`.claude/settings.local.json`, then `.claude/settings.json`) above the user file, so one repo
/// can set a window far shorter than `~/.claude/settings.json`. Staging must beat the shortest
/// window, not the user's: a 14d project under a 365d user file would otherwise lose sessions. An
/// Invalid or Unreadable file anywhere counts as the 7d fallback, so a broken file fails toward
/// staging early without hiding a known window shorter than that.
///
/// `user` is `~/.claude/settings.json`, not `$CLAUDE_CONFIG_DIR`: clyde reads transcripts from
/// `~/.claude` everywhere, so following the variable here alone would report on a directory the
/// catalog never sees.
pub fn resolve(managed_dir: &Path, user: &Path, projects: &[PathBuf]) -> Retention {
    let mut managed = None;
    for file in managed_files(managed_dir) {
        match file_retention(&file) {
            Some(unreadable @ Retention::Unreadable { .. }) => return unreadable,
            Some(found) => managed = Some(found),
            None => {}
        }
    }
    if let Some(managed) = managed {
        return managed;
    }
    let user = file_retention(user).unwrap_or(Retention::Default);
    projects
        .iter()
        .filter_map(|dir| project_retention(dir))
        .fold(user, shorter)
}

/// A project's own window, `None` when neither of its files sets the key (the user window applies).
/// The local file beats the shared one, as in Claude Code's precedence.
fn project_retention(dir: &Path) -> Option<Retention> {
    let claude = dir.join(".claude");
    file_retention(&claude.join("settings.local.json")).or_else(|| file_retention(&claude.join("settings.json")))
}

/// The window staging must beat of the two: the one that stages sooner by
/// [`Retention::stage_after_days`]. An unknown window (Invalid/Unreadable) counts as the 7d
/// fallback, so it wins over a long known window but never over a known one shorter than that.
/// A tie keeps `a`.
fn shorter(a: Retention, b: Retention) -> Retention {
    if b.stage_after_days() < a.stage_after_days() { b } else { a }
}

/// The managed files in Claude Code's merge order: `managed-settings.json`, then every non-hidden
/// `managed-settings.d/*.json` alphabetically. A later file's key replaces an earlier one's.
fn managed_files(dir: &Path) -> Vec<PathBuf> {
    let mut drop_ins: Vec<PathBuf> = std::fs::read_dir(dir.join("managed-settings.d"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .filter(|p| {
                    !p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with('.'))
                })
                .collect()
        })
        .unwrap_or_default();
    drop_ins.sort();
    std::iter::once(dir.join("managed-settings.json"))
        .chain(drop_ins)
        .collect()
}

/// What one settings file says about `cleanupPeriodDays`: `None` when the file is absent or does
/// not set the key.
fn file_retention(file: &Path) -> Option<Retention> {
    let unreadable = |reason: String| {
        debug!("file_retention: unreadable {}: {reason}", file.display());
        Some(Retention::Unreadable {
            file: file.to_path_buf(),
            reason,
        })
    };
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return unreadable(e.to_string()),
    };
    // An empty file sets nothing: Claude Code starts normally with a 0-byte settings file (one sits
    // read-only at a project root on a host this was measured on), so it is not a parse failure.
    if text.trim().is_empty() {
        debug!("file_retention: {} is empty", file.display());
        return None;
    }
    let json = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(map)) => map,
        Ok(_) => return unreadable("not a JSON object".to_string()),
        Err(e) => return unreadable(e.to_string()),
    };
    let value = json.get("cleanupPeriodDays")?;
    debug!("file_retention: {} sets {value}", file.display());
    Some(match value.as_u64() {
        Some(days) if days >= 1 => Retention::Set {
            days,
            file: file.to_path_buf(),
        },
        _ => Retention::Invalid {
            raw: value.to_string(),
            file: file.to_path_buf(),
        },
    })
}

impl Retention {
    /// How long a session sits idle before staging copies it: the retention window less
    /// [`STAGE_MARGIN_DAYS`], at least one day. Staging earlier only duplicates a transcript Claude
    /// Code still keeps: at a fixed 7d cutoff, a host on 365d retention held 55 GB of staged copies
    /// and only 0.2 GB of them outlived their live file.
    pub fn stage_after_days(&self) -> u64 {
        match self.days() {
            Some(days) => days.saturating_sub(STAGE_MARGIN_DAYS).max(1),
            None => FALLBACK_STAGE_AFTER_DAYS,
        }
    }

    /// The dormancy cutoff for staging: a session idle since at or before this instant is staged.
    pub fn stage_cutoff(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        cutoff_after(self.stage_after_days(), now)
    }
}

#[cfg(test)]
mod tests;
