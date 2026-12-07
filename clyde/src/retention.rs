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

/// The effective retention for the machine: managed settings (`$CLYDE_MANAGED_SETTINGS_DIR`, else
/// `/etc/claude-code`), else `<home>/.claude/settings.json`, else Claude Code's default.
pub fn effective(home: &Path) -> Retention {
    let managed = std::env::var_os(MANAGED_SETTINGS_DIR_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(MANAGED_SETTINGS_DIR));
    resolve(&managed, &home.join(".claude").join("settings.json"))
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
#[derive(Debug, PartialEq, Eq)]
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

/// Resolve the effective `cleanupPeriodDays`: the managed tier under `managed_dir` if any of its
/// files sets the key, else `user`, else Claude Code's default.
///
/// Project-scoped files (`.claude/settings{,.local}.json`) are not checked: they vary per repo,
/// and `doctor` reports on the machine. `user` is `~/.claude/settings.json`, not
/// `$CLAUDE_CONFIG_DIR`: clyde reads transcripts from `~/.claude` everywhere, so following the
/// variable here alone would report on a directory the catalog never sees.
pub fn resolve(managed_dir: &Path, user: &Path) -> Retention {
    let mut managed = None;
    for file in managed_files(managed_dir) {
        match file_retention(&file) {
            Some(unreadable @ Retention::Unreadable { .. }) => return unreadable,
            Some(found) => managed = Some(found),
            None => {}
        }
    }
    managed.unwrap_or_else(|| file_retention(user).unwrap_or(Retention::Default))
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
