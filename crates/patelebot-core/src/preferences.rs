//! User-level preferences at `~/.patelebot/preferences.toml`.
//!
//! Kept separate from `config.yaml`: this file holds user opt-in knobs only.
//! Missing file = defaults; corrupt file = warn + defaults (never block the
//! daemon on a broken preferences edit). `save()` writes a temp file and
//! renames it into place.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// File name relative to `paths.root` (`~/.patelebot/`).
pub const PREFERENCES_FILENAME: &str = "preferences.toml";

/// Top-level user preferences schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preferences {
    /// v0.9.7 (PRD F3.4) — opt out of the lazy "a newer patelebot is
    /// available" check surfaced by `patelebot status` / `doctor`. Defaults
    /// to `true`; a missing field in an older `preferences.toml` reads as
    /// `true` too (no network is ever done in a daemon loop — the check is
    /// lazy + >=20h-gated and only fires on those command paths).
    #[serde(default = "default_check_for_update")]
    pub check_for_update: bool,
}

/// Default for [`Preferences::check_for_update`] (on).
fn default_check_for_update() -> bool {
    true
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            check_for_update: default_check_for_update(),
        }
    }
}

/// Resolve `<paths.root>/preferences.toml`.
pub fn preferences_path(root: &Path) -> PathBuf {
    root.join(PREFERENCES_FILENAME)
}

/// Load preferences, returning defaults when the file is absent.
pub fn load(root: &Path) -> Result<Preferences> {
    let path = preferences_path(root);
    if !path.exists() {
        return Ok(Preferences::default());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("read preferences at {}", path.display()))?;
    toml::from_str(&raw).with_context(|| format!("parse preferences at {}", path.display()))
}

/// Production entry: load preferences; on any error, log + return defaults.
pub fn load_or_default(root: &Path) -> Preferences {
    match load(root) {
        Ok(prefs) => prefs,
        Err(err) => {
            tracing::warn!(
                error = %err,
                path = %preferences_path(root).display(),
                "preferences.toml unreadable; using defaults"
            );
            Preferences::default()
        }
    }
}

/// Atomically write preferences to `<root>/preferences.toml`.
pub fn save(root: &Path, prefs: &Preferences) -> Result<()> {
    std::fs::create_dir_all(root).with_context(|| format!("mkdir {}", root.display()))?;
    let raw = toml::to_string_pretty(prefs).context("serialize preferences")?;
    let path = preferences_path(root);
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, raw.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}
