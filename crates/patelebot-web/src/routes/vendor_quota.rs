//! `GET /api/v1/vendors/quota` — local subscription-quota snapshot.
//!
//! This fork drives **pi only**, and pi exposes no quota probe surface, so the
//! response always carries an empty `quotas` list. The endpoint stays so the
//! Web Console / API contract and OpenAPI document remain stable, and admin
//! gating stays in place.

use axum::{
    extract::State,
    response::{IntoResponse, Response},
    Extension, Json,
};

use crate::auth::{deny_non_admin, Identity};
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v1/vendors/quota",
    tag = "hosts",
    responses(
        (status = 200, description = "Per-vendor quota rows (always empty for the pi-only fork)", body = serde_json::Value),
        (status = 403, description = "Not the admin/owner"),
    ),
)]
pub(crate) async fn handle_vendor_quota(
    State(_app): State<AppState>,
    Extension(identity): Extension<Identity>,
) -> Response {
    if let Some(deny) = deny_non_admin(&identity) {
        return deny;
    }
    Json(serde_json::json!({ "quotas": [] })).into_response()
}
