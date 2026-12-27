//! `GET /api/v1/models` — the spawn-tuning discovery surface.
//!
//! `POST .../sessions` takes `model` + `effort` and forwards both to the
//! vendor verbatim (see [`super::sessions_api::CreateSessionForm`]). That
//! contract is only usable if a caller can find out what a given vendor
//! actually takes, so this route publishes the two axes side by side:
//!
//! - **models** — the ids a vendor reported in its own last handshake
//!   ([`patele_core::model_catalog`]), with `observed_at` + `source` so the
//!   reader can judge staleness. Never observed → `models: []` and both
//!   provenance fields `null`: an empty list is an honest "patele has not
//!   heard from this vendor yet", never a claim that it has no models.
//! - **efforts** — the reasoning-effort ladder, vendor-declared when the
//!   handshake said so, else patele's CLI-verified pinned fallback.
//!
//! **Advisory, never a gate.** patele does not validate `model`/`effort`
//! against this response, and a value missing here still rides to the
//! vendor, which owns the verdict on its own value set. Filtering a spawn
//! against a cached table is exactly how an explicit caller choice used to
//! turn into a silent vendor default.
//!
//! Every known vendor gets a row even when nothing was ever observed, so a
//! client can render a complete picker without cross-referencing
//! `/api/v1/capabilities` for the vendor list.
//!
//! Auth: machine capability data, not project data — merged into the
//! `/api/v1` [`OpenApiRouter`](utoipa_axum::router::OpenApiRouter) like
//! [`super::capabilities`], so the shared web-token gate applies and any
//! logged-in identity may read it. No project ACL is involved because no
//! project is named.

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Extension, Json,
};
use patele_core::host_registry::AGENT_PROBE_SPECS;
use patele_core::model_catalog::{load_model_catalog_in, supported_efforts_in};
use patele_harness::execution::pi_settings::pi_agent_defaults;
use patele_harness::model_catalog::effective_default_model_in;
use serde::Serialize;
use utoipa::ToSchema;

use crate::state::AppState;

/// One model a vendor reported for itself.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelEntry {
    /// Opaque vendor model id — pass this back as `model` verbatim.
    pub id: String,
    /// Vendor display label; `null` when the handshake carried none.
    pub display_name: Option<String>,
    /// Per-model effort tokens when the vendor declared them per model;
    /// empty when it declares the ladder once for the whole vendor (see
    /// [`VendorModels::efforts`]).
    pub efforts: Vec<String>,
}

/// One vendor's tuning axes.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct VendorModels {
    /// Vendor token (`pi` / `legacy harness` / `acp` / `pi` / `pi`) —
    /// the same string `POST .../sessions` accepts.
    pub vendor: String,
    /// RFC3339 capture time of the handshake behind [`Self::models`];
    /// `null` when this vendor has never been observed.
    pub observed_at: Option<String>,
    /// Which vendor protocol surface supplied [`Self::models`] (e.g.
    /// `"ACP session availableModels"`); `null` when never observed.
    pub source: Option<String>,
    /// Observed model ids; `[]` when never observed (NOT "has no models").
    pub models: Vec<ModelEntry>,
    /// The concrete id the vendor runs when no model is requested (what the
    /// picker's default row stands for); `null` until observed.
    pub default_model: Option<String>,
    /// Reasoning-effort ladder offered for this vendor: vendor-declared when
    /// its handshake said so, else the CLI-verified fallback. Empty means
    /// patele knows of no effort axis for this vendor (Pi today).
    pub efforts: Vec<String>,
}

/// `GET /api/v1/models` response.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ModelsResponse {
    /// One row per known vendor, in the registry's order.
    pub vendors: Vec<VendorModels>,
}

/// List each vendor's observed models + reasoning-effort ladder, for
/// populating a spawn composer. Advisory: patele never validates a spawn
/// against this list, so a value absent here still reaches the vendor.
#[utoipa::path(
    get,
    path = "/api/v1/models",
    tag = "models",
    responses((status = 200, description = "Per-vendor model catalog + effort ladders", body = ModelsResponse)),
)]
pub(crate) async fn handle_models(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> impl IntoResponse {
    let root = app.paths.root.clone();
    let catalog = load_model_catalog_in(&root);
    let pi_defaults = pi_agent_defaults();
    let owner = identity.owner_tag();
    let vendors = AGENT_PROBE_SPECS
        .iter()
        .map(|spec| {
            let entry = catalog.0.get(spec.vendor);
            VendorModels {
                vendor: spec.vendor.to_string(),
                observed_at: entry.map(|e| e.observed_at.clone()),
                source: entry.map(|e| e.source.clone()),
                models: entry
                    .map(|e| {
                        e.models
                            .iter()
                            .map(|m| ModelEntry {
                                id: m.id.clone(),
                                display_name: m.display_name.clone(),
                                efforts: m.efforts.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                // New-session default: web-picked default → Pi agent config
                // default → last observed vendor default.
                default_model: effective_default_model_in(
                    &root,
                    &owner,
                    spec.vendor,
                    pi_defaults.default_model.as_deref(),
                ),
                // Deliberately the harness helper rather than a local fold
                // over `entry.models`: the "vendor-declared, else pinned
                // fallback" precedence has ONE home, and a web-local copy
                // would be the second place to drift.
                efforts: supported_efforts_in(&root, spec.vendor),
            }
        })
        .collect();
    Json(ModelsResponse { vendors })
}

/// `POST /api/v1/reload` response.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReloadResponse {
    /// Always `true` on 200 (a failed probe answers 502 with `{error}`).
    pub reloaded: bool,
    /// How many models Pi reported in this reload.
    pub models: usize,
    /// RFC3339 capture time now recorded in the catalog.
    pub observed_at: String,
    /// The default model a new session starts on after this reload (from Pi's
    /// agent settings `defaultProvider`/`defaultModel`, else the web-picked
    /// default / observed fallback). `null` when none is known.
    pub default_model: Option<String>,
}

/// `POST /api/v1/reload`
///
/// Re-load the machine-side vendor facts the console renders — today that is
/// Pi's own model/provider list (the web peer of Pi's `/reload`): spawn a
/// short-lived `pi --mode rpc --no-session` probe, ask it
/// `get_available_models`, and rewrite `~/.patele/model-catalog.json`. A
/// model/provider added to Pi's config after patele's last spawn therefore
/// shows up in the web model picker immediately, without creating a session.
///
/// Also re-probes the cached `pi` binary version so a freshly installed/updated
/// Pi is picked up. Metadata only: no session is created, no prompt is sent,
/// no transcript is written. Any logged-in identity may call it (it is machine
/// capability data, like `GET /api/v1/models`). 502 when the Pi probe fails.
#[utoipa::path(
    post,
    path = "/api/v1/reload",
    tag = "models",
    responses(
        (status = 200, description = "Reloaded Pi's model catalog", body = ReloadResponse),
        (status = 502, description = "Pi probe failed; `{error}`", body = serde_json::Value),
        (status = 500, description = "Catalog write failed; `{error}`", body = serde_json::Value),
    ),
)]
pub(crate) async fn handle_reload(
    State(app): State<AppState>,
    Extension(identity): Extension<crate::auth::Identity>,
) -> Response {
    // Operator tooling: spawns a host-local probe, rewrites the shared model
    // catalog and clears the caller's web default override.
    if let Some(deny) = crate::auth::deny_non_admin(&identity) {
        return deny;
    }
    let owner = identity.owner_tag();
    let root = app.paths.root.clone();
    // A newly installed/upgraded Pi-compatible binary must be re-probed too —
    // the binary version probe is cached per path.
    let _ =
        tokio::task::spawn_blocking(|| patele_core::host_registry::probe_availability(true)).await;
    // Run the probe from the patele home (neutral cwd: no project-local Pi
    // settings ride in, only the user's global Pi config).
    let probe_cwd = if root.is_dir() {
        root.clone()
    } else {
        dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."))
    };
    // Probe every installed Pi-compatible backend (Pi-Bolt first, upstream Pi
    // second). An absent binary is skipped, never an error: the operator may
    // only have one of the two.
    let pi_defaults = pi_agent_defaults();
    let mut total = 0usize;
    let mut observed_at = String::new();
    let mut failures: Vec<String> = Vec::new();
    let mut probed = 0usize;
    for vendor in patele_harness::AgentVendor::ALL {
        if !patele_harness::vendor_available(*vendor) {
            continue;
        }
        match patele_harness::execution::pi_rpc::probe_available_models(*vendor, &probe_cwd).await {
            Ok(models) if !models.is_empty() => {
                let count = models.len();
                if let Err(err) = patele_core::model_catalog::record_vendor_models_in(
                    &root,
                    vendor.wire_name(),
                    patele_harness::execution::pi_rpc::PI_MODELS_SOURCE,
                    models,
                ) {
                    tracing::error!(%err, vendor = vendor.wire_name(), "POST /api/v1/reload: catalog write failed");
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(serde_json::json!({
                            "error": format!("could not write the {} model catalog: {err:#}", vendor.wire_name())
                        })),
                    )
                        .into_response();
                }
                // The settings "reload" re-reads Pi's configured default model
                // too (settings.json defaultProvider/defaultModel), not just the
                // available-model list.
                if let Some(default_model) = pi_defaults.default_model.as_deref() {
                    let _ = patele_core::model_catalog::record_vendor_default_model_in(
                        &root,
                        vendor.wire_name(),
                        Some(default_model),
                    );
                }
                total += count;
                probed += 1;
                if observed_at.is_empty() {
                    observed_at = load_model_catalog_in(&root)
                        .0
                        .get(vendor.wire_name())
                        .map(|entry| entry.observed_at.clone())
                        .unwrap_or_default();
                }
            }
            Ok(_) => failures.push(format!("{}: no available models", vendor.wire_name())),
            Err(err) => {
                tracing::warn!(%err, vendor = vendor.wire_name(), "POST /api/v1/reload: model probe failed");
                failures.push(format!("{}: {err}", vendor.wire_name()));
            }
        }
    }
    if probed == 0 {
        let detail = if failures.is_empty() {
            "no Pi-compatible backend is installed".to_string()
        } else {
            failures.join("; ")
        };
        return (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({"error": format!("reload failed: {detail}")})),
        )
            .into_response();
    }
    // A configured Pi default wins after an explicit reload: drop the
    // CALLER's older web-picked overrides so the picker / new sessions follow
    // the config file (other users keep theirs).
    if pi_defaults.default_model.is_some() {
        if let Err(err) = patele_core::model_catalog::clear_web_defaults_for_owner_in(&root, &owner)
        {
            tracing::warn!(%err, "POST /api/v1/reload: could not clear web default model");
        }
    }
    let default_model = effective_default_model_in(
        &root,
        &owner,
        "pi-bolt",
        pi_defaults.default_model.as_deref(),
    );
    Json(ReloadResponse {
        reloaded: true,
        models: total,
        observed_at,
        default_model,
    })
    .into_response()
}
