//! Best-effort last-seen model catalogs captured from vendor handshakes.
//!
//! The cache is advisory only. Adapters write the vendor facts they already
//! receive; no spawn path reads this file and a cache failure never fails a
//! session. The on-disk shape is a transparent vendor-keyed map at
//! `~/.patelebot/model-catalog.json` (honouring `PATELEBOT_HOME`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::adapter::patelebot_root_from_env;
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
    /// RFC3339 timestamp recorded by patelebot at capture time.
    pub observed_at: String,
    /// Vendor protocol surface that supplied the catalog.
    pub source: String,
    /// Vendor models, kept in vendor order.
    #[serde(default)]
    pub models: Vec<CatalogModel>,
    /// The concrete model id this vendor runs when patelebot requests no model
    /// (the picker's "default" row). Observed on a fresh session spawned
    /// without an explicit model or returned by the Pi model handshake.
    /// Advisory like the rest of this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// Per-vendor cache. Transparent serialization produces the owner-approved
/// `{vendor: {observed_at, source, models}}` top-level shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelCatalog(pub BTreeMap<String, VendorModelCatalog>);

static CATALOG_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Cache path under an injected patelebot root.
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
    patelebot_root_from_env()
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
        .with_context(|| format!("create patelebot root {}", root.display()))?;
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
        .with_context(|| format!("create patelebot root {}", root.display()))?;
    let bytes = serde_json::to_vec_pretty(&catalog).context("serialize model catalog")?;
    atomic_write_durable(&model_catalog_path_in(root), &bytes)
}

/// Environment-resolved twin of [`record_vendor_default_model_in`]; errors
/// are swallowed like every other catalog write.
pub fn record_vendor_default_model_best_effort(vendor: &str, model: Option<&str>) {
    if let Some(root) = patelebot_root_from_env() {
        let _ = record_vendor_default_model_in(&root, vendor, model);
    }
}

/// Environment-resolved adapter seam. Every error is intentionally swallowed:
/// catalog persistence is never part of the spawn/turn success contract.
pub fn record_vendor_models_best_effort(vendor: &str, source: &str, models: Vec<CatalogModel>) {
    if let Some(root) = patelebot_root_from_env() {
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
/// Empty = patelebot knows of no effort axis for that vendor (Pi's levels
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
    patelebot_root_from_env()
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
}
