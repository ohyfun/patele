//! Advisory patele-hub model catalog reader (`models.json`).
//!
//! The upstream hub publishes an optional `models.json` (`patele.models/v1`)
//! that surfaces vendor model ids, display names and effort ladders in the
//! status panel. It is advisory only and never gates session spawn. The file
//! is fetched through a hardened client (host allowlist, no redirects, size
//! cap), verified with sha256, and cached under `~/.patele/hub-cache/`.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Upper bound on a fetched `models.json` body.
pub const MAX_HUB_BODY_BYTES: usize = 1024 * 1024;

/// Env var overriding the patele-hub raw-content base, for deterministic
/// tests and self-hosted mirrors.
pub const HUB_BASE_ENV: &str = "PATELE_HUB_BASE";

/// Raw-content base for the patele-hub catalog, tracking `main`.
pub const HUB_RAW_BASE: &str = "https://raw.githubusercontent.com/firstintent/patele-hub/main";

/// Join a raw-content `base` with a repo-relative `path`, tolerating a
/// trailing slash on `base`.
pub fn raw_url(base: &str, path: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), path)
}

/// Resolve the active hub raw-content base.
pub fn hub_base() -> String {
    hub_base_from(std::env::var(HUB_BASE_ENV).ok())
}

fn hub_base_from(raw: Option<String>) -> String {
    raw.unwrap_or_else(|| HUB_RAW_BASE.to_string())
}

/// Advisory hub-wide model catalog (`models.json`, schema
/// `patele.models/v1`). It is never consulted by session spawn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubModelsCatalog {
    /// Exact schema discriminator (`patele.models/v1`).
    pub schema: String,
    /// Hub maintainer's RFC3339 update timestamp.
    pub updated_at: String,
    /// Vendor wire name to its advisory catalog.
    pub vendors: std::collections::BTreeMap<String, HubVendorModels>,
}

/// One vendor block in [`HubModelsCatalog`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubVendorModels {
    /// Hub-advertised default model id, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Advisory model rows in hub order.
    #[serde(default)]
    pub models: Vec<HubModel>,
}

/// One advisory hub model row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubModel {
    /// Opaque vendor model id.
    pub id: String,
    /// Human-readable vendor/community label, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Small advisory alias set maintained by the hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Confirmed context window, when the hub has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// Verified hub snapshot handed to the status panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubModelsSnapshot {
    /// Parsed and schema-validated catalog.
    pub catalog: HubModelsCatalog,
    /// SHA-256 of the exact `models.json` bytes.
    pub revision: String,
    /// True when a verified cache is being used after refresh failed or its
    /// TTL expired.
    pub stale: bool,
}

/// Honest advisory source state. The upstream file is optional, so every
/// fetch/cache failure degrades to `Unavailable` instead of failing `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubModelsState {
    /// A verified fresh or stale snapshot.
    Available(HubModelsSnapshot),
    /// No verified source is available.
    Unavailable,
}

/// Refresh cadence for `models.json`. A fresh verified cache avoids network;
/// an expired one is returned as stale if refresh cannot complete.
pub const HUB_MODELS_TTL_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HubModelsCacheMeta {
    sha256: String,
    fetched_at: String,
}

/// Errors from the advisory models catalog fetch/cache path.
#[derive(Debug, Error)]
pub enum HubError {
    /// The underlying `reqwest` call failed (DNS / TLS / connect / read).
    #[error("hub fetch failed for `{what}`: {source}")]
    Http {
        /// What was being fetched.
        what: String,
        /// The underlying transport error.
        #[source]
        source: reqwest::Error,
    },
    /// The hub returned a non-success HTTP status (e.g. 404).
    #[error("hub fetch for `{what}` returned HTTP {status} ({url})")]
    BadStatus {
        /// What was being fetched.
        what: String,
        /// The HTTP status code.
        status: u16,
        /// The URL that was fetched.
        url: String,
    },
    /// The fetch URL's host is not allowed (only github raw and loopback).
    #[error("fetch for `{what}` refused: host `{host}` is not an allowed source host ({url})")]
    HostNotAllowed {
        /// What was being fetched.
        what: String,
        /// The disallowed host.
        host: String,
        /// The URL that was refused.
        url: String,
    },
    /// The optional `models.json` exists but is not valid `patele.models/v1`.
    #[error("hub models catalog is malformed: {0}")]
    BadModels(String),
    /// Cached `models.json` bytes do not match the sidecar SHA.
    #[error("hub models cache integrity check failed: expected sha256 {expected}, got {actual}")]
    ModelsCacheShaMismatch {
        /// SHA stored alongside the last successful fetch.
        expected: String,
        /// SHA computed over the cached bytes.
        actual: String,
    },
    /// The fetched body exceeded [`MAX_HUB_BODY_BYTES`].
    #[error("fetched `{what}` exceeds the {max} byte cap — refusing")]
    TooLarge {
        /// What was being fetched.
        what: String,
        /// The byte cap that was exceeded.
        max: usize,
    },
    /// A local disk write / cache read/write failed.
    #[error("{0}")]
    Write(String),
}

/// Build the hardened reqwest client used for every hub fetch: 30s timeout
/// and **redirects refused** (`Policy::none()`). A 3xx to an arbitrary host
/// (open-redirect / typo-squat) becomes a non-success status the caller
/// rejects as [`HubError::BadStatus`] rather than silently fetching attacker
/// content.
fn hardened_client(what: &str, url: &str) -> Result<reqwest::Client, HubError> {
    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    let builder = if url_is_loopback(url) {
        builder.no_proxy()
    } else {
        builder
    };
    builder.build().map_err(|source| HubError::Http {
        what: what.to_string(),
        source,
    })
}

fn url_is_loopback(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
    else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Hosts patele will fetch plugin/index content from — the curation gate. A
/// body is only pulled from a registered source's host (today every source,
/// incl. the hub's own first-party tree, is github raw) at an immutable
/// pinned-sha path. Loopback is additionally allowed for the in-process test
/// hub. A future GitLab / self-hosted source extends this list.
const ALLOWED_FETCH_HOSTS: &[&str] = &["raw.githubusercontent.com"];

/// True when `url`'s host is on the fetch allowlist (or loopback, for tests).
fn host_is_allowed(url: &str) -> bool {
    if url_is_loopback(url) {
        return true;
    }
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .map(|host| {
            ALLOWED_FETCH_HOSTS
                .iter()
                .any(|h| host.eq_ignore_ascii_case(h))
        })
        .unwrap_or(false)
}

/// GET `url` with the hardened client and return the body bytes, enforcing
/// the status / size guards. `what` labels the fetch for error messages.
async fn fetch_bytes(client: &reqwest::Client, url: &str, what: &str) -> Result<Vec<u8>, HubError> {
    // Host-allowlist gate (PRD §四): refuse any host that isn't a registered
    // source host before a single byte leaves the process.
    if !host_is_allowed(url) {
        let host = reqwest::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .unwrap_or_default();
        return Err(HubError::HostNotAllowed {
            what: what.to_string(),
            host,
            url: url.to_string(),
        });
    }
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|source| HubError::Http {
            what: what.to_string(),
            source,
        })?;
    if !resp.status().is_success() {
        return Err(HubError::BadStatus {
            what: what.to_string(),
            status: resp.status().as_u16(),
            url: url.to_string(),
        });
    }
    // Bounded read: reject before reading a byte if Content-Length is over the
    // cap; otherwise accumulate and bail the instant we cross it (covers a
    // lying / absent Content-Length).
    if resp
        .content_length()
        .is_some_and(|n| n as usize > MAX_HUB_BODY_BYTES)
    {
        return Err(HubError::TooLarge {
            what: what.to_string(),
            max: MAX_HUB_BODY_BYTES,
        });
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|source| HubError::Http {
        what: what.to_string(),
        source,
    })? {
        if buf.len() + chunk.len() > MAX_HUB_BODY_BYTES {
            return Err(HubError::TooLarge {
                what: what.to_string(),
                max: MAX_HUB_BODY_BYTES,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Parse and validate `models.json`. Unknown fields are tolerated for forward
/// compatibility, but the schema tag and every vendor/model id are required.
fn parse_models_catalog(bytes: &[u8]) -> Result<HubModelsCatalog, HubError> {
    let catalog: HubModelsCatalog =
        serde_json::from_slice(bytes).map_err(|err| HubError::BadModels(err.to_string()))?;
    if catalog.schema != "patele.models/v1" {
        return Err(HubError::BadModels(format!(
            "unsupported schema `{}`",
            catalog.schema
        )));
    }
    for (vendor, entry) in &catalog.vendors {
        if vendor.trim().is_empty() {
            return Err(HubError::BadModels("vendor key is empty".to_string()));
        }
        if entry.models.iter().any(|model| model.id.trim().is_empty()) {
            return Err(HubError::BadModels(format!(
                "vendor `{vendor}` contains an empty model id"
            )));
        }
    }
    Ok(catalog)
}

fn models_cache_paths(paths: &patele_core::PatelePaths) -> (PathBuf, PathBuf) {
    let dir = paths.hub_cache_dir();
    (dir.join("models.json"), dir.join("models.meta.json"))
}

fn read_models_cache(
    paths: &patele_core::PatelePaths,
) -> Result<Option<(HubModelsSnapshot, chrono::DateTime<chrono::Utc>)>, HubError> {
    let (body_path, meta_path) = models_cache_paths(paths);
    if !body_path.exists() && !meta_path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&body_path).map_err(|err| {
        HubError::Write(format!(
            "read hub models cache {}: {err}",
            body_path.display()
        ))
    })?;
    let meta_bytes = std::fs::read(&meta_path).map_err(|err| {
        HubError::Write(format!(
            "read hub models cache metadata {}: {err}",
            meta_path.display()
        ))
    })?;
    let meta: HubModelsCacheMeta = serde_json::from_slice(&meta_bytes)
        .map_err(|err| HubError::BadModels(format!("cache metadata: {err}")))?;
    let actual = sha256_hex(&bytes);
    if !sha_eq(&actual, &meta.sha256) {
        return Err(HubError::ModelsCacheShaMismatch {
            expected: meta.sha256,
            actual,
        });
    }
    let fetched_at = chrono::DateTime::parse_from_rfc3339(&meta.fetched_at)
        .map_err(|err| HubError::BadModels(format!("cache fetched_at: {err}")))?
        .with_timezone(&chrono::Utc);
    Ok(Some((
        HubModelsSnapshot {
            catalog: parse_models_catalog(&bytes)?,
            revision: actual,
            stale: false,
        },
        fetched_at,
    )))
}

/// Load advisory hub `models.json` with a verified TTL cache.
///
/// A fresh cache is returned without network. Otherwise `{base}/models.json`
/// is fetched through the same host allowlist, redirect refusal, timeout, and
/// byte cap as `index.json`; valid bytes replace the cache atomically. A 404,
/// offline host, malformed body, or cache integrity failure never fails the
/// caller: a previously verified cache is returned with `stale=true`, else the
/// state is honestly [`HubModelsState::Unavailable`].
pub async fn load_models_catalog(
    base: &str,
    paths: &patele_core::PatelePaths,
    force_refresh: bool,
) -> HubModelsState {
    let now = chrono::Utc::now();
    let cached = read_models_cache(paths).ok().flatten();
    if !force_refresh {
        if let Some((snapshot, fetched_at)) = &cached {
            let age = now.signed_duration_since(*fetched_at).num_seconds();
            if (0..=HUB_MODELS_TTL_SECS).contains(&age) {
                return HubModelsState::Available(snapshot.clone());
            }
        }
    }

    let url = raw_url(base, "models.json");
    let fetched = match hardened_client("models.json", &url) {
        Ok(client) => fetch_bytes(&client, &url, "models.json").await,
        Err(err) => Err(err),
    };
    if let Ok(bytes) = fetched {
        if let Ok(catalog) = parse_models_catalog(&bytes) {
            let revision = sha256_hex(&bytes);
            let (body_path, meta_path) = models_cache_paths(paths);
            let meta = HubModelsCacheMeta {
                sha256: revision.clone(),
                fetched_at: now.to_rfc3339(),
            };
            // Cache writes decorate a successful advisory fetch. A local disk
            // failure must not turn a usable in-memory catalog into unavailable.
            if write_cache_atomic(&body_path, &bytes).is_ok() {
                if let Ok(meta_bytes) = serde_json::to_vec_pretty(&meta) {
                    let _ = write_cache_atomic(&meta_path, &meta_bytes);
                }
            }
            return HubModelsState::Available(HubModelsSnapshot {
                catalog,
                revision,
                stale: false,
            });
        }
    }

    match cached {
        Some((mut snapshot, _)) => {
            snapshot.stale = true;
            HubModelsState::Available(snapshot)
        }
        None => HubModelsState::Unavailable,
    }
}

/// Atomic tmp + rename write of the index cache (mirrors
/// `patele_core::config::save`): ensure the parent dir, write `.tmp`, rename
/// over the final path so a crash mid-write can't leave a torn cache.
fn write_cache_atomic(cache_path: &Path, bytes: &[u8]) -> Result<(), HubError> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            HubError::Write(format!("create hub cache dir {}: {e}", parent.display()))
        })?;
    }
    let tmp = cache_path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)
        .map_err(|e| HubError::Write(format!("write hub cache tmp {}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, cache_path).map_err(|e| {
        HubError::Write(format!(
            "rename hub cache {} -> {}: {e}",
            tmp.display(),
            cache_path.display()
        ))
    })?;
    Ok(())
}

/// Lower-hex sha256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        // Two lowercase hex nibbles per byte (no `hex` crate dependency).
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        out.push(char::from_digit((b & 0x0f) as u32, 16).unwrap());
    }
    out
}

/// Case-insensitive hex compare so an UPPERCASE `content_sha` in the index
/// still matches our lowercase digest. (Both sides are short fixed strings;
/// constant-time isn't required — this is integrity, not a secret compare.)
fn sha_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_is_lowercase_and_known() {
        // sha256("") is the well-known empty-string digest.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha_eq_is_case_insensitive() {
        assert!(sha_eq("ABC123", "abc123"));
        assert!(!sha_eq("abc", "abd"));
    }

    #[test]
    fn hub_base_honours_env_override() {
        // Unset → the core default; set → verbatim (the override is a base URL,
        // never merged or validated here).
        assert_eq!(hub_base_from(None), HUB_RAW_BASE);
        assert_eq!(
            hub_base_from(Some("https://example.test/raw".to_string())),
            "https://example.test/raw"
        );
    }

    const MODELS_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/hub_models_v1.json");
    const BAD_SHA_META_FIXTURE: &[u8] =
        include_bytes!("../tests/fixtures/hub_models_bad_sha.meta.json");

    fn test_paths(root: &std::path::Path) -> patele_core::PatelePaths {
        patele_core::PatelePaths {
            root: root.to_path_buf(),
            projects_root: root.join("projects"),
        }
    }

    #[test]
    fn models_fixture_parses_v1_schema() {
        let catalog = parse_models_catalog(MODELS_FIXTURE).unwrap();
        assert_eq!(catalog.schema, "patele.models/v1");
        assert_eq!(catalog.vendors["claude"].default.as_deref(), Some("sonnet"));
        assert_eq!(
            catalog.vendors["claude"].models[0].aliases,
            ["deep", "refactor"]
        );
        assert_eq!(
            catalog.vendors["codex"].models[0].display_name.as_deref(),
            Some("GPT 5.6 Sol Medium")
        );
    }

    #[tokio::test]
    async fn models_absent_degrades_to_unavailable_without_network() {
        let root = tempfile::tempdir().unwrap();
        let state = load_models_catalog(
            "https://example.invalid/patele-hub",
            &test_paths(root.path()),
            false,
        )
        .await;
        assert_eq!(state, HubModelsState::Unavailable);
    }

    #[tokio::test]
    async fn models_bad_sha_cache_is_refused_without_network() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let (body_path, meta_path) = models_cache_paths(&paths);
        std::fs::create_dir_all(body_path.parent().unwrap()).unwrap();
        std::fs::write(body_path, MODELS_FIXTURE).unwrap();
        std::fs::write(meta_path, BAD_SHA_META_FIXTURE).unwrap();

        let state = load_models_catalog("https://example.invalid/patele-hub", &paths, false).await;
        assert_eq!(state, HubModelsState::Unavailable);
    }

    #[tokio::test]
    async fn expired_verified_models_cache_survives_refresh_as_stale() {
        let root = tempfile::tempdir().unwrap();
        let paths = test_paths(root.path());
        let (body_path, meta_path) = models_cache_paths(&paths);
        std::fs::create_dir_all(body_path.parent().unwrap()).unwrap();
        std::fs::write(&body_path, MODELS_FIXTURE).unwrap();
        let meta = HubModelsCacheMeta {
            sha256: sha256_hex(MODELS_FIXTURE),
            fetched_at: "2020-01-01T00:00:00Z".to_string(),
        };
        std::fs::write(meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let state = load_models_catalog("https://example.invalid/patele-hub", &paths, false).await;
        let HubModelsState::Available(snapshot) = state else {
            panic!("verified stale cache should render");
        };
        assert!(snapshot.stale);
        assert_eq!(snapshot.catalog.vendors["claude"].models[0].id, "opus");
    }
}
