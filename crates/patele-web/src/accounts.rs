//! Account logins — passwords, browser sessions, and the bootstrap admin.
//!
//! The web console used to be "present the token you found on disk". That is
//! fine for one operator on a trusted host and wrong for anything else: no
//! per-person identity, no revocation, and the secret ends up in URLs. This
//! module is the replacement the console actually logs in with:
//!
//! - **Passwords** are stored as Argon2id PHC strings ([`hash_password`]) and
//!   verified with the same hasher ([`verify_password`]). Never plaintext, never
//!   a fast digest, and a missing/!parseable hash fails closed.
//! - **Sessions** are opaque 32-byte tokens handed to the browser in an
//!   HttpOnly cookie. Only the SHA-256 of a token is stored ([`SessionStore`]),
//!   so a leaked session file cannot be replayed.
//! - **The bootstrap admin** is created on first use: `patele` / `patele`, with
//!   `must_change_password`, so a fresh install has a way in and no lingering
//!   default (the first login is forced through a password change).
//!
//! Threat model, stated honestly: this is the same single-host trust boundary
//! as before (the daemon runs as one OS user). Passwords + sessions raise the
//! bar against a hostile web page / LAN attacker and give per-person
//! revocation; they are not a sandbox.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use patele_core::tenants::{Tenant, TenantRegistry, UserRole};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Name of the browser session cookie. `__Host-` would be stricter but requires
/// HTTPS + Path=/ with no Domain; this instance is often plain-HTTP on a LAN.
pub const SESSION_COOKIE: &str = "patele_session";

/// How long one login lasts (absolute; the record is refreshed on use only up
/// to this cap, so an active tab does not live forever).
pub const SESSION_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Username/password of the account created on a fresh install. The password
/// must be changed on first login — the flag is set with it.
pub const BOOTSTRAP_USER: &str = "patele";
const BOOTSTRAP_PASSWORD: &str = "patele";

/// Minimum password length for anything set through the API.
pub const MIN_PASSWORD_LEN: usize = 8;

/// Hash a password with Argon2id (default params) into a PHC string.
pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|err| anyhow::anyhow!("password hash failed: {err}"))
}

/// Verify `password` against a stored PHC string. A missing or malformed hash
/// is a FAILED verification, never a pass.
pub fn verify_password(stored: Option<&str>, password: &str) -> bool {
    let Some(stored) = stored else {
        return false;
    };
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Why a password was rejected — the caller renders this verbatim.
pub fn password_problem(username: &str, password: &str) -> Option<&'static str> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Some("password must be at least 8 characters");
    }
    if password.eq_ignore_ascii_case(username) {
        return Some("password must not be the username");
    }
    // The bootstrap default is the one string that must never survive.
    if password == BOOTSTRAP_PASSWORD {
        return Some("password must not be the default `patele`");
    }
    None
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sha256_hex(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One browser login. Only ever stored hashed (keyed by `sha256(token)`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub user_id: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// On-disk shape of the session store (`secrets/sessions.json`, 0600).
#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionFile {
    #[serde(default)]
    sessions: HashMap<String, Session>,
}

/// Opaque browser sessions. Persisted so a daemon restart does not log every
/// open tab out; a token that is not in the map is rejected, which is what makes
/// logout actually work.
#[derive(Debug)]
pub struct SessionStore {
    path: Option<PathBuf>,
    sessions: RwLock<HashMap<String, Session>>,
}

impl SessionStore {
    /// In-memory only (tests, `--no-auth` runs).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            sessions: RwLock::new(HashMap::new()),
        }
    }

    /// Load `secrets/sessions.json`, dropping anything already expired.
    pub fn load(path: PathBuf) -> Self {
        let mut sessions: HashMap<String, Session> = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<SessionFile>(&bytes).ok())
            .map(|file| file.sessions)
            .unwrap_or_default();
        let now = now_secs();
        sessions.retain(|_, session| session.expires_at > now);
        Self {
            path: Some(path),
            sessions: RwLock::new(sessions),
        }
    }

    /// Mint a session for `user_id`, returning the RAW token (the only time it
    /// exists outside the browser).
    pub fn create(&self, user_id: &str) -> String {
        let mut raw = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut raw);
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let now = now_secs();
        if let Ok(mut map) = self.sessions.write() {
            map.insert(
                sha256_hex(&token),
                Session {
                    user_id: user_id.to_string(),
                    created_at: now,
                    expires_at: now + SESSION_TTL.as_secs() as i64,
                },
            );
        }
        self.persist();
        token
    }

    /// The live session behind a raw cookie value, if any (expired ⇒ dropped).
    pub fn resolve(&self, token: &str) -> Option<Session> {
        let key = sha256_hex(token);
        let now = now_secs();
        let session = self
            .sessions
            .read()
            .ok()
            .and_then(|map| map.get(&key).cloned());
        match session {
            Some(session) if session.expires_at > now => Some(session),
            Some(_) => {
                self.destroy(token);
                None
            }
            None => None,
        }
    }

    /// Drop one session (logout / expiry).
    pub fn destroy(&self, token: &str) {
        if let Ok(mut map) = self.sessions.write() {
            map.remove(&sha256_hex(token));
        }
        self.persist();
    }

    /// Drop every session of a user (user deleted / password changed).
    pub fn destroy_user(&self, user_id: &str) {
        self.destroy_user_except(user_id, None);
    }

    /// Drop every session of `user_id` EXCEPT the one raw token `keep` (the
    /// caller's own tab on a password change — signing the caller out of the
    /// tab they just used contradicts "every OTHER session is signed out").
    pub fn destroy_user_except(&self, user_id: &str, keep: Option<&str>) {
        let keep_key = keep.filter(|token| !token.is_empty()).map(sha256_hex);
        if let Ok(mut map) = self.sessions.write() {
            map.retain(|key, session| {
                session.user_id != user_id || keep_key.as_deref() == Some(key.as_str())
            });
        }
        self.persist();
    }

    fn persist(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let snapshot = self
            .sessions
            .read()
            .map(|map| SessionFile {
                sessions: map.clone(),
            })
            .unwrap_or_default();
        let Ok(body) = serde_json::to_vec_pretty(&snapshot) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 0600: this file is a bearer credential store.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(path)
            {
                use std::io::Write;
                let _ = file.write_all(&body);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::write(path, body);
        }
    }
}

/// Failed-login throttle: `5` failures per `5` minutes per (username, client).
/// In memory on purpose — a restart clearing the counters is acceptable, and a
/// disk-backed counter would be a new file to leak.
#[derive(Debug, Default)]
pub struct LoginLimiter {
    failures: Mutex<HashMap<String, (u32, i64)>>,
}

const MAX_FAILURES: u32 = 5;
const FAILURE_WINDOW_SECS: i64 = 300;

impl LoginLimiter {
    /// Whether this (username, client) pair is currently refused.
    pub fn blocked(&self, key: &str) -> bool {
        let now = now_secs();
        let Ok(mut map) = self.failures.lock() else {
            return false;
        };
        match map.get(key) {
            Some((count, first)) if now - first < FAILURE_WINDOW_SECS => *count >= MAX_FAILURES,
            Some(_) => {
                map.remove(key);
                false
            }
            None => false,
        }
    }

    /// Record one failure.
    pub fn fail(&self, key: &str) {
        let now = now_secs();
        if let Ok(mut map) = self.failures.lock() {
            let entry = map.entry(key.to_string()).or_insert((0, now));
            if now - entry.1 >= FAILURE_WINDOW_SECS {
                *entry = (0, now);
            }
            entry.0 += 1;
        }
    }

    /// Clear the counter (successful login).
    pub fn succeed(&self, key: &str) {
        if let Ok(mut map) = self.failures.lock() {
            map.remove(key);
        }
    }
}

/// The identity a stored account resolves to: an admin account IS the instance
/// owner; everyone else is a tenant scoped to what they own.
pub fn identity_of(tenant: &Tenant) -> crate::auth::Identity {
    match tenant.role {
        UserRole::Admin => crate::auth::Identity::admin(),
        UserRole::Member => crate::auth::Identity::tenant(tenant.id.clone()),
    }
}

/// Create the bootstrap admin on a fresh install, and adopt the pre-accounts
/// `secrets/web-token` as its API token so the CLI (`patele flow`, host
/// commands) keeps working without re-login.
///
/// Idempotent: an existing admin is left alone; an existing registry without an
/// admin gets one promoted rather than a second account invented.
pub fn ensure_bootstrap_admin(users_dir: &Path, legacy_token_path: &Path) -> Result<()> {
    let mut registry = TenantRegistry::load(users_dir);
    let admin_exists = registry.list().iter().any(|t| t.role == UserRole::Admin);
    if admin_exists {
        return Ok(());
    }
    // A tenant that already carries the handle is promoted (a pre-accounts
    // install had no roles, so the first account becomes the owner).
    let target_id = match registry.by_handle(BOOTSTRAP_USER) {
        Some(existing) => {
            let id = existing.id.clone();
            registry.set_role(&id, UserRole::Admin);
            id
        }
        None => {
            let created = registry.add(BOOTSTRAP_USER);
            let id = created.id.clone();
            registry.set_role(&id, UserRole::Admin);
            let hash = hash_password(BOOTSTRAP_PASSWORD)?;
            registry.set_password(&id, Some(hash), true);
            id
        }
    };
    // Adopt the old global token as this account's API token when it exists:
    // scripts that already hold it keep authenticating (as admin). The account
    // is either brand new (its minted token was never handed out) or a promoted
    // pre-accounts tenant, so replacing the token cannot break a caller.
    if let Ok(legacy) = std::fs::read_to_string(legacy_token_path) {
        let legacy = legacy.trim();
        if !legacy.is_empty() {
            if let Some(slot) = registry_mut_token(&mut registry, &target_id) {
                *slot = legacy.to_string();
            }
        }
    }
    registry
        .save_one(users_dir, &target_id)
        .context("persist the bootstrap admin")?;
    Ok(())
}

fn registry_mut_token<'a>(registry: &'a mut TenantRegistry, id: &str) -> Option<&'a mut String> {
    registry
        .tenants
        .iter_mut()
        .find(|t| t.id == id)
        .map(|t| &mut t.web_token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_verify_and_never_round_trip_the_plaintext() {
        let hash = hash_password("correct horse battery").unwrap();
        assert!(hash.starts_with("$argon2"));
        assert!(!hash.contains("correct horse"));
        assert!(verify_password(Some(&hash), "correct horse battery"));
        assert!(!verify_password(Some(&hash), "wrong"));
        assert!(!verify_password(None, "correct horse battery"));
        assert!(!verify_password(Some("not-a-phc-string"), "x"));
    }

    #[test]
    fn password_policy_rejects_short_username_and_the_default() {
        assert!(password_problem("alice", "short").is_some());
        assert!(password_problem("alice", "alicealice").is_none());
        assert!(password_problem("Alice", "alice").is_some());
        assert!(password_problem("patele", "patele").is_some());
    }

    #[test]
    fn a_session_resolves_until_it_is_destroyed() {
        let store = SessionStore::in_memory();
        let token = store.create("u1");
        let session = store.resolve(&token).expect("live session");
        assert_eq!(session.user_id, "u1");
        store.destroy(&token);
        assert!(store.resolve(&token).is_none());
    }

    #[test]
    fn destroying_a_user_drops_every_tab_but_not_other_users() {
        let store = SessionStore::in_memory();
        let a1 = store.create("u1");
        let a2 = store.create("u1");
        let b = store.create("u2");
        store.destroy_user("u1");
        assert!(store.resolve(&a1).is_none());
        assert!(store.resolve(&a2).is_none());
        assert!(store.resolve(&b).is_some());
    }

    #[test]
    fn the_limiter_blocks_after_five_failures_and_clears_on_success() {
        let limiter = LoginLimiter::default();
        for _ in 0..MAX_FAILURES {
            assert!(!limiter.blocked("alice|127.0.0.1"));
            limiter.fail("alice|127.0.0.1");
        }
        assert!(limiter.blocked("alice|127.0.0.1"));
        limiter.succeed("alice|127.0.0.1");
        assert!(!limiter.blocked("alice|127.0.0.1"));
    }

    #[test]
    fn the_bootstrap_admin_is_created_once_and_requires_a_change() {
        let tmp = tempfile::tempdir().unwrap();
        let users = tmp.path().join("users");
        let legacy = tmp.path().join("web-token");
        std::fs::create_dir_all(&users).unwrap();
        std::fs::write(&legacy, "legacy-api-token").unwrap();

        ensure_bootstrap_admin(&users, &legacy).unwrap();
        let registry = TenantRegistry::load(&users);
        let admin = registry.by_handle("patele").expect("admin exists");
        assert_eq!(admin.role, UserRole::Admin);
        assert!(admin.must_change_password);
        assert!(verify_password(admin.password_hash.as_deref(), "patele"));
        assert_eq!(
            admin.web_token, "legacy-api-token",
            "the old global token becomes the admin's API token"
        );

        // Second call: no second account, no password reset.
        ensure_bootstrap_admin(&users, &legacy).unwrap();
        assert_eq!(TenantRegistry::load(&users).list().len(), 1);
    }
}
