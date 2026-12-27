//! Best-effort last-seen model catalogs captured from vendor handshakes.
//!
//! The cache is advisory only. Adapters write the vendor facts they already
//! receive; no spawn path reads this file and a cache failure never fails a
//! session. The on-disk shape is a transparent vendor-keyed map at
//! `~/.patele/model-catalog.json` (honouring `PATELE_HOME`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::adapter::patele_root_from_env;
use crate::execution::fs_atomic::atomic_write_durable;

/// One vendor-reported model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogModel {
    /// Opaque model id passed to the vendor verbatim.
    pub id: String,
    /// Vendor display label when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Vendor-supported reasoning effort tokens when supplied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub efforts: Vec<String>,
}

/// Last successful observation for one vendor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorModelCatalog {
    /// RFC3339 timestamp recorded by patele at capture time.
    pub observed_at: String,
    /// Vendor protocol surface that supplied the catalog.
    pub source: String,
    /// Vendor models, kept in vendor order.
    #[serde(default)]
    pub models: Vec<CatalogModel>,
    /// The concrete model id this vendor runs when patele requests no model
    /// (the picker's "default" row). Observed on a fresh session spawned
    /// without an explicit model or returned by the Pi model handshake.
    /// Advisory like the rest of this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Web-level new-session defaults persisted by patele (never written into
/// Pi's own global config — red line: 配置足迹 = 只写自家注册与显式设置).
/// The web `POST /sessions/{sid}/model` switch records the model here so a
/// fresh web session keeps the model the user picked. Keyed by
/// `<owner>|<vendor>`: per identity (a tenant's pick must never change another
/// user's default) and per backend (`pi-bolt` vs `pi`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WebDefaults {
    #[serde(default)]
    defaults: BTreeMap<String, String>,
}

pub fn web_defaults_path_in(root: &Path) -> PathBuf {
    root.join("web-defaults.json")
}

fn web_default_key(owner: &str, vendor: &str) -> String {
    format!("{}|{}", owner.trim(), vendor.trim())
}

fn load_web_defaults_in(root: &Path) -> WebDefaults {
    std::fs::read(web_defaults_path_in(root))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<WebDefaults>(&bytes).ok())
        .unwrap_or_default()
}

/// Last model `owner` picked for `vendor` in the web console, if any.
pub fn load_web_default_model_in(root: &Path, owner: &str, vendor: &str) -> Option<String> {
    load_web_defaults_in(root)
        .defaults
        .get(&web_default_key(owner, vendor))
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
}

fn write_web_defaults_in(root: &Path, defaults: &WebDefaults) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(defaults).context("serialize web defaults")?;
    std::fs::create_dir_all(root)
        .with_context(|| format!("create patele root {}", root.display()))?;
    atomic_write_durable(&web_defaults_path_in(root), &bytes)
}

/// Persist (or clear, with `None`) `owner`'s web-picked default model for one
/// vendor. Other owners'/vendors' picks are preserved.
pub fn record_web_default_model_in(
    root: &Path,
    owner: &str,
    vendor: &str,
    model: Option<&str>,
) -> Result<()> {
    let mut defaults = load_web_defaults_in(root);
    let key = web_default_key(owner, vendor);
    match model.map(str::trim).filter(|model| !model.is_empty()) {
        Some(model) => {
            defaults.defaults.insert(key, model.to_string());
        }
        None => {
            defaults.defaults.remove(&key);
        }
    }
    write_web_defaults_in(root, &defaults)
}

/// Drop every web-picked default `owner` holds (the settings "reload" action
/// re-reads the Pi config default, so the picker/new sessions follow it).
pub fn clear_web_defaults_for_owner_in(root: &Path, owner: &str) -> Result<()> {
    let mut defaults = load_web_defaults_in(root);
    let prefix = format!("{}|", owner.trim());
    let before = defaults.defaults.len();
    defaults.defaults.retain(|key, _| !key.starts_with(&prefix));
    if defaults.defaults.len() == before {
        return Ok(());
    }
    write_web_defaults_in(root, &defaults)
}

/// The model a NEW web session should start on: `owner`'s web-picked default
/// for the vendor, else the user's Pi agent config default, else the vendor's
/// last observed default. One precedence chain shared by `GET /api/v1/models`,
/// `POST /api/v1/reload` and `plan_new_session`.
pub fn effective_default_model_in(
    root: &Path,
    owner: &str,
    vendor: &str,
    pi_config_default: Option<&str>,
) -> Option<String> {
    load_web_default_model_in(root, owner, vendor)
        .or_else(|| {
            pi_config_default
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            load_model_catalog_in(root)
                .0
                .get(vendor)
                .and_then(|entry| entry.default_model.clone())
        })
}

/// Per-vendor cache. Transparent serialization produces the owner-approved
/// `{vendor: {observed_at, source, models}}` top-level shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelCatalog(pub BTreeMap<String, VendorModelCatalog>);

static CATALOG_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Cache path under an injected patele root.
pub fn model_catalog_path_in(root: &Path) -> PathBuf {
    root.join("model-catalog.json")
}

/// Read an injected cache. Missing, unreadable, or corrupt files deliberately
/// degrade to an empty catalog: this cache must never obstruct a session.
pub fn load_model_catalog_in(root: &Path) -> ModelCatalog {
    std::fs::read(model_catalog_path_in(root))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Read the environment-resolved cache, or an empty catalog when no home can
/// be resolved.
pub fn load_model_catalog() -> ModelCatalog {
    patele_root_from_env()
        .as_deref()
        .map(load_model_catalog_in)
        .unwrap_or_default()
}

/// Atomically replace one vendor's last-seen entry under an injected root.
/// Empty captures are ignored so a transient vendor omission cannot erase a
/// useful prior observation.
pub fn record_vendor_models_in(
    root: &Path,
    vendor: &str,
    source: &str,
    models: Vec<CatalogModel>,
) -> Result<()> {
    let vendor = vendor.trim();
    if vendor.is_empty() || models.is_empty() {
        return Ok(());
    }
    let lock = CATALOG_WRITE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("model catalog write lock poisoned"))?;
    std::fs::create_dir_all(root)
        .with_context(|| format!("create patele root {}", root.display()))?;
    let mut catalog = load_model_catalog_in(root);
    // A model-list refresh must not forget the separately observed default.
    let default_model = catalog
        .0
        .get(vendor)
        .and_then(|entry| entry.default_model.clone());
    catalog.0.insert(
        vendor.to_string(),
        VendorModelCatalog {
            observed_at: chrono::Utc::now().to_rfc3339(),
            source: source.to_string(),
            models,
            default_model,
        },
    );
    let bytes = serde_json::to_vec_pretty(&catalog).context("serialize model catalog")?;
    atomic_write_durable(&model_catalog_path_in(root), &bytes)
}

/// Record the concrete model a vendor ran when no model was requested.
/// Callers pass `None`/blank when they do not know (explicit model, resume),
/// which is a no-op so a later observation never erases a good one.
pub fn record_vendor_default_model_in(
    root: &Path,
    vendor: &str,
    model: Option<&str>,
) -> Result<()> {
    let vendor = vendor.trim();
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(());
    };
    if vendor.is_empty() {
        return Ok(());
    }
    let lock = CATALOG_WRITE_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("model catalog write lock poisoned"))?;
    let mut catalog = load_model_catalog_in(root);
    let entry = catalog.0.entry(vendor.to_string()).or_default();
    if entry.default_model.as_deref() == Some(model) {
        return Ok(());
    }
    entry.default_model = Some(model.to_string());
    std::fs::create_dir_all(root)
        .with_context(|| format!("create patele root {}", root.display()))?;
    let bytes = serde_json::to_vec_pretty(&catalog).context("serialize model catalog")?;
    atomic_write_durable(&model_catalog_path_in(root), &bytes)
}

/// Environment-resolved twin of [`record_vendor_default_model_in`]; errors
/// are swallowed like every other catalog write.
pub fn record_vendor_default_model_best_effort(vendor: &str, model: Option<&str>) {
    if let Some(root) = patele_root_from_env() {
        let _ = record_vendor_default_model_in(&root, vendor, model);
    }
}

/// Environment-resolved adapter seam. Every error is intentionally swallowed:
/// catalog persistence is never part of the spawn/turn success contract.
pub fn record_vendor_models_best_effort(vendor: &str, source: &str, models: Vec<CatalogModel>) {
    if let Some(root) = patele_root_from_env() {
        let _ = record_vendor_models_in(&root, vendor, source, models);
    }
}

/// Reasoning-effort levels a vendor is known to accept, **vendor-first**: the
/// union of what its own last handshake declared (per-model `efforts` in the
/// catalog above) and, only when the catalog has nothing to say, a pinned set
/// verified against the installed CLI.
///
/// This is an AFFORDANCE, never a gate — it populates menus and `--help` text
/// so a caller is offered what the vendor actually takes. A value that is not
/// in this list is still passed through to the vendor, which owns the verdict:
/// dropping a caller's explicit pick because a cached table didn't recognise
/// it is exactly the failure mode this module exists to end.
///
/// Empty = patele knows of no effort axis for that vendor (Pi's levels
/// are per-model "variants" its handshake does not enumerate today).
pub fn supported_efforts_in(root: &Path, vendor: &str) -> Vec<String> {
    let vendor = vendor.trim().to_ascii_lowercase();
    let mut out: Vec<String> = Vec::new();
    if let Some(entry) = load_model_catalog_in(root).0.get(&vendor) {
        for model in &entry.models {
            for effort in &model.efforts {
                let effort = effort.trim();
                if !effort.is_empty() && !out.iter().any(|e| e == effort) {
                    out.push(effort.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        out = pinned_efforts(&vendor);
    }
    out
}

/// Environment-resolved [`supported_efforts_in`].
pub fn supported_efforts(vendor: &str) -> Vec<String> {
    patele_root_from_env()
        .as_deref()
        .map(|root| supported_efforts_in(root, vendor))
        .unwrap_or_else(|| pinned_efforts(&vendor.trim().to_ascii_lowercase()))
}

/// Cold-start effort ladder. Pi declares its own effort levels in the RPC
/// `get_available_models` handshake, so there is no pinned fallback: an empty
/// list until the handshake speaks is the honest answer.
fn pinned_efforts(_vendor: &str) -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_observed_default_survives_model_refreshes_and_blank_reports() {
        let tmp = tempfile::tempdir().unwrap();
        record_vendor_models_in(tmp.path(), "future", "t", vec![model("a")]).unwrap();
        record_vendor_default_model_in(tmp.path(), "future", Some("gpt-x")).unwrap();
        record_vendor_models_in(tmp.path(), "future", "t", vec![model("b")]).unwrap();
        record_vendor_default_model_in(tmp.path(), "future", None).unwrap();
        record_vendor_default_model_in(tmp.path(), "future", Some("  ")).unwrap();
        let entry = load_model_catalog_in(tmp.path())
            .0
            .remove("future")
            .unwrap();
        assert_eq!(entry.default_model.as_deref(), Some("gpt-x"));
        assert_eq!(entry.models, vec![model("b")]);
        // A vendor seen only through its default still gets an entry.
        record_vendor_default_model_in(tmp.path(), "other", Some("other-9")).unwrap();
        let other = load_model_catalog_in(tmp.path()).0.remove("other").unwrap();
        assert_eq!(other.default_model.as_deref(), Some("other-9"));
        assert!(other.models.is_empty());
    }

    fn model(id: &str) -> CatalogModel {
        CatalogModel {
            id: id.to_string(),
            display_name: Some(format!("Display {id}")),
            efforts: vec!["low".to_string(), "high".to_string()],
        }
    }

    /// The ladder a caller is OFFERED comes from Pi's handshake; there is no
    /// pinned cold-start vendor ladder and unknown vendors get an empty list.
    #[test]
    fn supported_efforts_prefer_the_vendors_own_declaration() {
        let root = tempfile::tempdir().unwrap();
        assert!(supported_efforts_in(root.path(), "pi").is_empty());
        assert!(supported_efforts_in(root.path(), "nope").is_empty());

        record_vendor_models_in(
            root.path(),
            "pi",
            "Pi RPC get_available_models",
            vec![CatalogModel {
                id: "pi-model".into(),
                display_name: Some("Pi Model".into()),
                efforts: vec!["low".into(), "high".into(), "ludicrous".into()],
            }],
        )
        .unwrap();
        assert_eq!(
            supported_efforts_in(root.path(), "pi"),
            vec!["low", "high", "ludicrous"]
        );
    }

    #[test]
    fn injected_cache_round_trips_vendors_without_clobbering() {
        let root = tempfile::tempdir().unwrap();
        record_vendor_models_in(
            root.path(),
            "pi",
            "Pi RPC get_available_models",
            vec![model("p1")],
        )
        .unwrap();
        record_vendor_models_in(root.path(), "future", "model/list", vec![model("f5")]).unwrap();

        let got = load_model_catalog_in(root.path());
        assert_eq!(got.0["pi"].models[0].id, "p1");
        assert_eq!(got.0["future"].source, "model/list");
        assert!(!got.0["future"].observed_at.is_empty());
        assert!(!model_catalog_path_in(root.path())
            .with_file_name("model-catalog.json.tmp")
            .exists());
    }

    #[test]
    fn corrupt_or_missing_cache_is_tolerated() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(load_model_catalog_in(root.path()), ModelCatalog::default());
        std::fs::write(model_catalog_path_in(root.path()), b"{not-json").unwrap();
        assert_eq!(load_model_catalog_in(root.path()), ModelCatalog::default());
    }

    #[test]
    fn empty_capture_preserves_last_seen_entry() {
        let root = tempfile::tempdir().unwrap();
        record_vendor_models_in(
            root.path(),
            "pi",
            "Pi RPC get_available_models",
            vec![model("k2")],
        )
        .unwrap();
        record_vendor_models_in(root.path(), "pi", "Pi RPC get_available_models", Vec::new())
            .unwrap();
        assert_eq!(
            load_model_catalog_in(root.path()).0["pi"].models[0].id,
            "k2"
        );
    }

    #[test]
    fn web_default_wins_then_pi_config_then_observed_default() {
        let root = tempfile::tempdir().unwrap();
        record_vendor_models_in(root.path(), "pi", "t", vec![model("obs/default")]).unwrap();
        record_vendor_default_model_in(root.path(), "pi", Some("obs/default")).unwrap();
        assert_eq!(
            effective_default_model_in(root.path(), "user:alice", "pi", None).as_deref(),
            Some("obs/default")
        );
        assert_eq!(
            effective_default_model_in(
                root.path(),
                "user:alice",
                "pi",
                Some("acme/config-default")
            )
            .as_deref(),
            Some("acme/config-default")
        );
        record_web_default_model_in(root.path(), "user:alice", "pi", Some("acme/web-picked"))
            .unwrap();
        assert_eq!(
            load_web_default_model_in(root.path(), "user:alice", "pi").as_deref(),
            Some("acme/web-picked")
        );
        // Per-owner + per-vendor: another user or the other backend is untouched.
        assert_eq!(
            load_web_default_model_in(root.path(), "user:bob", "pi"),
            None
        );
        assert_eq!(
            load_web_default_model_in(root.path(), "user:alice", "pi-bolt"),
            None
        );
        assert_eq!(
            effective_default_model_in(
                root.path(),
                "user:alice",
                "pi",
                Some("acme/config-default")
            )
            .as_deref(),
            Some("acme/web-picked")
        );
        // Clearing one owner leaves other owners alone.
        record_web_default_model_in(root.path(), "user:bob", "pi", Some("acme/bob")).unwrap();
        clear_web_defaults_for_owner_in(root.path(), "user:alice").unwrap();
        assert_eq!(
            load_web_default_model_in(root.path(), "user:alice", "pi"),
            None
        );
        assert_eq!(
            load_web_default_model_in(root.path(), "user:bob", "pi").as_deref(),
            Some("acme/bob")
        );
        assert_eq!(
            effective_default_model_in(
                root.path(),
                "user:alice",
                "pi",
                Some("acme/config-default")
            )
            .as_deref(),
            Some("acme/config-default")
        );
    }
}
