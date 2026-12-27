//! Read-only view of the user's Pi agent configuration (`<agent-dir>/settings.json`).
//!
//! This is the **read** side only — patele never writes Pi's global config
//! (red line: 配置足迹 = 只写自家注册与显式设置). The settings file is the same
//! one `pi` / `pi-bolt` load, so a model configured there is the vendor's own
//! default for a fresh session.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Defaults declared by the user's Pi agent `settings.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiAgentDefaults {
    /// Canonical `provider/model-id` (the same shape `PiModel::canonical_id`
    /// and the model catalog use). `None` when the file omits either
    /// `defaultProvider` or `defaultModel` (Pi itself needs both to apply a
    /// configured default).
    pub default_model: Option<String>,
    /// `defaultThinkingLevel` verbatim when configured.
    pub default_effort: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPiSettings {
    #[serde(default)]
    default_provider: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    default_thinking_level: Option<String>,
}

/// `<agent_dir>/settings.json`.
pub fn pi_agent_settings_path_in(agent_dir: &Path) -> PathBuf {
    agent_dir.join("settings.json")
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Parse the Pi agent defaults from an injected agent directory. Missing or
/// malformed files degrade to no configured default (never an error: this is
/// advisory input for the web default-model display).
pub fn pi_agent_defaults_in(agent_dir: &Path) -> PiAgentDefaults {
    let Ok(raw) = std::fs::read_to_string(pi_agent_settings_path_in(agent_dir)) else {
        return PiAgentDefaults::default();
    };
    let Ok(settings) = serde_json::from_str::<RawPiSettings>(&raw) else {
        return PiAgentDefaults::default();
    };
    let provider = non_empty(settings.default_provider.as_deref());
    let model = non_empty(settings.default_model.as_deref());
    let default_model = match (provider, model) {
        // Pi resolves `restore(defaultProvider, defaultModelId)`; the catalog's
        // canonical id is always `provider/model-id`.
        (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
        (None, Some(model)) if model.contains('/') => Some(model.to_string()),
        _ => None,
    };
    PiAgentDefaults {
        default_model,
        default_effort: non_empty(settings.default_thinking_level.as_deref()).map(str::to_string),
    }
}

/// Environment-resolved twin (`PI_CODING_AGENT_DIR` → `~/.pi/agent`).
pub fn pi_agent_defaults() -> PiAgentDefaults {
    pi_agent_defaults_in(&crate::execution::pi_sessions::pi_agent_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_provider_and_model_into_the_canonical_id() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            pi_agent_settings_path_in(tmp.path()),
            r#"{"defaultProvider":"wireseal","defaultModel":"wireseal/fast","defaultThinkingLevel":"high"}"#,
        )
        .unwrap();
        let defaults = pi_agent_defaults_in(tmp.path());
        assert_eq!(
            defaults.default_model.as_deref(),
            Some("wireseal/wireseal/fast")
        );
        assert_eq!(defaults.default_effort.as_deref(), Some("high"));
    }

    #[test]
    fn model_without_provider_is_used_only_when_it_is_canonical() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            pi_agent_settings_path_in(tmp.path()),
            r#"{"defaultModel":"acme/pro-1"}"#,
        )
        .unwrap();
        assert_eq!(
            pi_agent_defaults_in(tmp.path()).default_model.as_deref(),
            Some("acme/pro-1")
        );
        std::fs::write(
            pi_agent_settings_path_in(tmp.path()),
            r#"{"defaultModel":"pro-1"}"#,
        )
        .unwrap();
        assert_eq!(pi_agent_defaults_in(tmp.path()).default_model, None);
    }

    #[test]
    fn missing_or_malformed_settings_degrade_to_no_default() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(pi_agent_defaults_in(tmp.path()), PiAgentDefaults::default());
        std::fs::write(pi_agent_settings_path_in(tmp.path()), "{not json").unwrap();
        assert_eq!(pi_agent_defaults_in(tmp.path()), PiAgentDefaults::default());
    }
}
