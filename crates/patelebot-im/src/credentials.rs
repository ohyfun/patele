//! Credentials reader for `~/.patelebot/im/credentials.json`.
//!
//! File layout (mode 0600 enforced on POSIX):
//!
//! ```json
//! {
//!   "telegram": { "bot_token": "...", "allowed_chat_ids": ["12345"] }
//! }
//! ```
//!
//! All platform fields are optional — the daemon enables a Channel
//! only when its credentials block is present and complete.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Top-level credentials document.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Credentials {
    /// Telegram bot credentials (long-polling getUpdates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram: Option<TelegramCreds>,
}

/// Telegram bot credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TelegramCreds {
    /// The token printed by @BotFather.
    pub bot_token: String,
    /// Chat IDs the daemon is allowed to read from. Empty = accept
    /// any chat the bot has been added to (NOT recommended for prod).
    #[serde(default)]
    pub allowed_chat_ids: Vec<String>,
    /// Answer only messages that @-mention the bot in a group chat / channel
    /// (DMs are always answered). `false` (default) = answer every message
    /// from an allowed sender. Symmetric on every IM; the rule itself lives in
    /// [`crate::transport::MentionPolicy`].
    #[serde(default)]
    pub require_mention: bool,
}

/// Default credentials file path (`~/.patelebot/secrets/im-credentials.json`,
/// v0.8.20 layout). Resolved via [`patelebot_core::PatelebotPaths::from_env`] so it
/// honours `PATELEBOT_HOME` (multi-instance `~/.patelebot2`), falling back to the
/// hard path only if home resolution fails.
pub fn default_path() -> PathBuf {
    patelebot_core::PatelebotPaths::from_env()
        .map(|p| p.im_credentials_path())
        .unwrap_or_else(|_| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/"))
                .join(".patelebot")
                .join("secrets")
                .join("im-credentials.json")
        })
}

/// Load credentials from the given path (or [`default_path`] when
/// `None`). Returns an empty [`Credentials`] when the file is missing
/// — the daemon treats "no creds → no channels" as a normal startup
/// state for mock / dev use.
pub fn load(path: Option<&Path>) -> Result<Credentials> {
    let owned;
    let p: &Path = match path {
        Some(p) => p,
        None => {
            owned = default_path();
            &owned
        }
    };
    if !p.exists() {
        return Ok(Credentials::default());
    }
    let body =
        fs::read_to_string(p).with_context(|| format!("read credentials at {}", p.display()))?;
    let creds: Credentials = serde_json::from_str(&body)
        .with_context(|| format!("parse credentials at {}", p.display()))?;
    #[cfg(unix)]
    enforce_0600(p)?;
    Ok(creds)
}

/// Persist credentials to disk with mode 0600 (POSIX only). Used by
/// `patelebot-creator` skill when first storing a paste-time bot token;
/// production use is read-only.
pub fn save(path: &Path, creds: &Credentials) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir -p {}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(creds).context("serialize credentials")?;
    fs::write(path, body).with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perm = fs::metadata(path)?.permissions();
        perm.set_mode(0o600);
        fs::set_permissions(path, perm)?;
    }
    Ok(())
}

#[cfg(unix)]
fn enforce_0600(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perm = fs::metadata(p)?.permissions();
    let mode = perm.mode() & 0o777;
    if mode & 0o077 != 0 {
        // The file is readable by group/others — refuse to load.
        anyhow::bail!(
            "credentials file {} has mode {:o}; must be 0600 (chmod 600 {})",
            p.display(),
            mode,
            p.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_missing_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("none.json");
        let creds = load(Some(&path)).unwrap();
        assert!(creds.telegram.is_none());
    }

    #[test]
    fn round_trip_telegram_only() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("c.json");
        let original = Credentials {
            telegram: Some(TelegramCreds {
                bot_token: "TEST:abc".into(),
                allowed_chat_ids: vec!["12345".into()],
                require_mention: false,
            }),
        };
        save(&path, &original).unwrap();
        let back = load(Some(&path)).unwrap();
        assert_eq!(back, original);
    }

    #[test]
    #[cfg(unix)]
    fn rejects_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("loose.json");
        let original = Credentials {
            telegram: Some(TelegramCreds {
                bot_token: "x".into(),
                allowed_chat_ids: vec![],
                require_mention: false,
            }),
        };
        save(&path, &original).unwrap();
        // Loosen to 0644 — load should refuse.
        let mut p = fs::metadata(&path).unwrap().permissions();
        p.set_mode(0o644);
        fs::set_permissions(&path, p).unwrap();
        let err = load(Some(&path)).unwrap_err();
        assert!(err.to_string().contains("must be 0600"));
    }
}
