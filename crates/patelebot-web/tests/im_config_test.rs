//! patelebot — `/api/v1/config/im/*` integration tests (Telegram only).
//!
//! Cover the masked read (no plaintext secret in the body), the
//! validate-before-persist PUTs (token checked against a mock base before
//! landing on disk), the async telegram `chat_id` capture, and the web-token
//! gate.
//!
//! ## Mock + isolation discipline
//!
//! - **Creds path:** every test points `AppState::with_creds_path` at a
//!   tempdir file so the real `~/.patelebot/im/credentials.json` is never read
//!   or written (test-isolation rule).
//! - **Telegram HTTP:** an in-test axum mock stands in for the Telegram Bot
//!   API, injected via the `PATELEBOT_TELEGRAM_API_BASE` env override. That is
//!   process-global, so the env-mutating PUT tests are `#[serial]`. The async
//!   `chat_id` capture test uses the `spawn_chat_id_poll_for_test` seam
//!   (explicit base, no env) so it needs no serialization.

use std::net::SocketAddr;
use std::time::Duration;

use axum::{routing::get, Json, Router};
use patelebot_core::PatelebotPaths;
use patelebot_im::credentials::{self, Credentials, TelegramCreds};
use patelebot_web::{router_with_state, AppState, AuthState};
use serde_json::Value;
use serial_test::serial;
use tempfile::TempDir;
use tokio::net::TcpListener;

const TOKEN_HEX: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

fn fake_paths(root: &std::path::Path) -> PatelebotPaths {
    PatelebotPaths {
        root: root.join(".patelebot"),
        projects_root: root.join("projects"),
    }
}

/// Spin the full patelebot-web router with the given state on a loopback port.
async fn spawn_app(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router_with_state(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    addr
}

/// Build an `AppState` whose creds live under `tmp` (never the real home).
fn state_with_creds(tmp: &TempDir, auth: AuthState) -> (AppState, std::path::PathBuf) {
    let paths = fake_paths(tmp.path());
    let creds_path = tmp.path().join("creds.json");
    let state = AppState::with_auth(paths, auth).with_creds_path(creds_path.clone());
    (state, creds_path)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

// --------------------------------------------------------------------------
// Telegram mock (getMe + getUpdates)
// --------------------------------------------------------------------------

/// Spawn an axum mock for the Telegram Bot API on a loopback port. `getMe`
/// returns the given `ok` + username; `getUpdates` returns a single message
/// from `chat_id`. Returns the base URL (`http://127.0.0.1:<port>`), which
/// the handler reaches via the `{base}/bot{token}/<method>` shape.
///
/// The real Telegram path is `/bot<token>/getMe` with NO slash between
/// `bot` and the token (the token itself carries a `:`), so a single
/// fallback handler dispatches on the path suffix rather than a typed route
/// param (which can't cleanly capture `bot111:TOK`).
async fn spawn_telegram_mock(get_me_ok: bool, username: &str, chat_id: i64) -> String {
    use axum::http::Uri;
    let username = username.to_string();
    let handler = move |uri: Uri| {
        let username = username.clone();
        async move {
            let path = uri.path();
            if path.ends_with("/getMe") {
                Json(serde_json::json!({
                    "ok": get_me_ok,
                    "result": if get_me_ok {
                        serde_json::json!({"username": username})
                    } else {
                        Value::Null
                    },
                }))
            } else if path.ends_with("/getUpdates") {
                Json(serde_json::json!({
                    "ok": true,
                    "result": [
                        {"update_id": 1, "message": {"chat": {"id": chat_id}}}
                    ],
                }))
            } else {
                Json(serde_json::json!({"ok": false}))
            }
        }
    };
    let app = Router::new().fallback(get(handler));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    tokio::task::yield_now().await;
    format!("http://{addr}")
}

// --------------------------------------------------------------------------
// GET /config/im — masked read
// --------------------------------------------------------------------------

#[tokio::test]
async fn get_im_config_masks_secrets() {
    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    // Seed creds with a telegram token on disk.
    let creds = Credentials {
        telegram: Some(TelegramCreds {
            bot_token: "111222:SUPERSECRETTOKENvalue".into(),
            allowed_chat_ids: vec!["98765".into()],
            require_mention: false,
        }),
    };
    credentials::save(&creds_path, &creds).unwrap();

    let addr = spawn_app(state).await;
    let resp = client()
        .get(format!("http://{addr}/api/v1/config/im"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let raw = resp.text().await.unwrap();

    // HARD: the raw body must NOT contain the full secret.
    assert!(
        !raw.contains("SUPERSECRETTOKENvalue"),
        "bot_token leaked into GET body: {raw}"
    );
    // And no `bot_token` key at all.
    let v: Value = serde_json::from_str(&raw).unwrap();
    let tg = v.get("telegram").unwrap();
    assert!(tg.get("bot_token").is_none(), "no bot_token key");
    assert_eq!(tg.get("configured").unwrap(), true);
    assert_eq!(tg.get("chat_id_count").unwrap(), 1);
    assert!(tg
        .get("bot_token_last4")
        .unwrap()
        .as_str()
        .unwrap()
        .ends_with("alue")); // last-4 of "...value"
                             // transport (no-TLS) warning present.
    assert!(v.get("transport_warning").unwrap().as_str().unwrap().len() > 10);
}

#[tokio::test]
async fn get_im_config_empty_when_no_creds() {
    let tmp = TempDir::new().unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;
    let resp = client()
        .get(format!("http://{addr}/api/v1/config/im"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert!(v.get("telegram").unwrap().is_null());
}

// --------------------------------------------------------------------------
// PUT /config/im/telegram — validate + persist (env-injected mock base)
// --------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn put_telegram_valid_token_persists() {
    let base = spawn_telegram_mock(true, "mypatelebotbot", 555).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);

    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;

    let client = client();
    let resp = client
        .put(format!("http://{addr}/api/v1/config/im/telegram"))
        .json(&serde_json::json!({"bot_token": "111:GOODTOKEN"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v.get("ok").unwrap(), true);
    assert_eq!(v.get("restart_required").unwrap(), true);
    assert_eq!(v.get("bot_username").unwrap(), "@mypatelebotbot");
    assert!(v.get("note").is_some(), "restart note present");

    // Persisted on disk with the token.
    let saved = credentials::load(Some(&creds_path)).unwrap();
    let tg = saved.telegram.expect("telegram block persisted");
    assert_eq!(tg.bot_token, "111:GOODTOKEN");

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
}

#[tokio::test]
#[serial]
async fn put_telegram_preserves_existing_chat_ids() {
    let base = spawn_telegram_mock(true, "bot2", 1).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);

    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    // Seed an existing token + chat id; a re-PUT of the token must keep the
    // chat id allowlist.
    credentials::save(
        &creds_path,
        &Credentials {
            telegram: Some(TelegramCreds {
                bot_token: "old".into(),
                allowed_chat_ids: vec!["42".into()],
                require_mention: false,
            }),
        },
    )
    .unwrap();
    let addr = spawn_app(state).await;

    let client = client();
    let resp = client
        .put(format!("http://{addr}/api/v1/config/im/telegram"))
        .json(&serde_json::json!({"bot_token": "new:TOKEN"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let saved = credentials::load(Some(&creds_path)).unwrap();
    let tg = saved.telegram.unwrap();
    assert_eq!(tg.bot_token, "new:TOKEN");
    assert_eq!(tg.allowed_chat_ids, vec!["42".to_string()]);

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
}

#[tokio::test]
#[serial]
async fn put_telegram_bad_token_is_400_no_persist() {
    // getMe returns ok:false → handler must 400 and NOT write the file.
    let base = spawn_telegram_mock(false, "", 0).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);

    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;

    let client = client();
    let resp = client
        .put(format!("http://{addr}/api/v1/config/im/telegram"))
        .json(&serde_json::json!({"bot_token": "111:BADTOKEN"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let v: Value = resp.json().await.unwrap();
    assert!(v
        .get("error")
        .unwrap()
        .as_str()
        .unwrap()
        .contains("rejected"));
    // No file written.
    assert!(
        !creds_path.exists(),
        "bad token must not persist credentials"
    );

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
}

#[tokio::test]
async fn put_telegram_empty_token_is_400() {
    let tmp = TempDir::new().unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;
    let client = client();
    let resp = client
        .put(format!("http://{addr}/api/v1/config/im/telegram"))
        .json(&serde_json::json!({"bot_token": "   "}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

// --------------------------------------------------------------------------
// Async telegram chat_id capture (no env — explicit-base test seam)
// --------------------------------------------------------------------------

#[tokio::test]
async fn chat_id_capture_writes_into_allowlist() {
    // A token is already on disk (precondition for capture); the mock
    // getUpdates returns chat_id 777.
    let base = spawn_telegram_mock(true, "bot", 777).await;
    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    credentials::save(
        &creds_path,
        &Credentials {
            telegram: Some(TelegramCreds {
                bot_token: "111:TOK".into(),
                allowed_chat_ids: vec![],
                require_mention: false,
            }),
        },
    )
    .unwrap();

    // Drive the background poll directly via the test seam (explicit base).
    patelebot_web::routes::im_config::spawn_chat_id_poll_for_test(
        state.im_poll.clone(),
        "111:TOK".into(),
        base,
    );

    let addr = spawn_app(state).await;

    // Poll the GET endpoint until it reports `captured` (the background task
    // resolves quickly against the mock).
    let client = client();
    let mut captured = None;
    for _ in 0..50 {
        let v: Value = client
            .get(format!("http://{addr}/api/v1/config/im/telegram/chat-id"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if v.get("status").unwrap() == "captured" {
            captured = Some(v);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let v = captured.expect("chat_id capture should reach `captured`");
    // last-4 of "777" is the short-mask all-stars form (≤4 chars).
    assert!(v.get("chat_id_last4").is_some());

    // Persisted into the allowlist.
    let saved = credentials::load(Some(&creds_path)).unwrap();
    let tg = saved.telegram.unwrap();
    assert_eq!(tg.allowed_chat_ids, vec!["777".to_string()]);
}

#[tokio::test]
async fn chat_id_poll_idle_when_not_started() {
    let tmp = TempDir::new().unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;
    let v: Value = client()
        .get(format!("http://{addr}/api/v1/config/im/telegram/chat-id"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v.get("status").unwrap(), "idle");
}

#[tokio::test]
async fn chat_id_start_without_token_is_400() {
    let tmp = TempDir::new().unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;
    let client = client();
    let resp = client
        .post(format!(
            "http://{addr}/api/v1/config/im/telegram/chat-id/start"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

// --------------------------------------------------------------------------
// `require_mention` — the group-reply switch
// --------------------------------------------------------------------------

/// Creds with the Telegram bot configured and the switch off.
fn telegram_creds() -> Credentials {
    Credentials {
        telegram: Some(TelegramCreds {
            bot_token: "111:tg-secret".into(),
            allowed_chat_ids: vec!["42".into()],
            require_mention: false,
        }),
    }
}

/// The owner flips the switch with one flag — no token re-entered — and the
/// masked read reports it back.
#[tokio::test]
async fn require_mention_switch_keeps_the_token() {
    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    credentials::save(&creds_path, &telegram_creds()).unwrap();
    let addr = spawn_app(state).await;

    let url = format!("http://{addr}/api/v1/config/im/telegram/require-mention");
    let r = client()
        .put(&url)
        .json(&serde_json::json!({"require_mention": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["platform"], "telegram");
    assert_eq!(v["require_mention"], true);
    assert_eq!(
        v["restart_required"], true,
        "standalone web: no live reload"
    );

    let saved = credentials::load(Some(&creds_path)).unwrap();
    assert!(saved.telegram.as_ref().unwrap().require_mention);
    assert_eq!(saved.telegram.as_ref().unwrap().bot_token, "111:tg-secret");

    // The masked read carries it.
    let status: Value = client()
        .get(format!("http://{addr}/api/v1/config/im"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["telegram"]["require_mention"], true);

    // And back off.
    let r = client()
        .put(&url)
        .json(&serde_json::json!({"require_mention": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let saved = credentials::load(Some(&creds_path)).unwrap();
    assert!(!saved.telegram.as_ref().unwrap().require_mention);
}

#[tokio::test]
async fn require_mention_switch_refuses_unknown_and_unconfigured_ims() {
    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    let addr = spawn_app(state).await;
    let put = |platform: &str| {
        client()
            .put(format!(
                "http://{addr}/api/v1/config/im/{platform}/require-mention"
            ))
            .json(&serde_json::json!({"require_mention": true}))
            .send()
    };

    // Nothing configured yet: the bot says so, nothing is written.
    assert_eq!(put("telegram").await.unwrap().status(), 400);
    // A typo is a 400, never a silent no-op.
    let r = put("slakc").await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("telegram"));
    assert!(
        !creds_path.exists()
            || credentials::load(Some(&creds_path))
                .unwrap()
                .telegram
                .is_none(),
        "a refused flip writes nothing"
    );
}

/// The switch is the owner's: a tenant is refused, and the endpoint sits
/// behind the web-token gate like the rest of `/config/im`.
#[tokio::test]
async fn require_mention_switch_is_admin_only_behind_the_gate() {
    use patelebot_core::tenants::TenantRegistry;
    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let mut reg = TenantRegistry::default();
    let alice = reg.add("alice");
    reg.save(&paths.users_dir()).unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::enabled(TOKEN_HEX.into()));
    credentials::save(&creds_path, &telegram_creds()).unwrap();
    let addr = spawn_app(state).await;
    let url = format!("http://{addr}/api/v1/config/im/telegram/require-mention");
    let body = serde_json::json!({"require_mention": true});

    let r = client().put(&url).json(&body).send().await.unwrap();
    assert_eq!(r.status(), 401);
    let r = client()
        .put(&url)
        .header(
            "Authorization",
            format!("Bearer patelebot:{}", alice.web_token),
        )
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403, "a tenant cannot flip the owner's bot");
    assert!(
        !credentials::load(Some(&creds_path))
            .unwrap()
            .telegram
            .unwrap()
            .require_mention
    );
    let r = client()
        .put(&url)
        .header("Authorization", format!("Bearer patelebot:{TOKEN_HEX}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

/// Saving the token again (a rotated bot token, a re-run setup) is not a
/// reason to forget how the bot was told to behave in groups.
#[tokio::test]
#[serial]
async fn re_saving_the_credentials_keeps_the_require_mention_switch() {
    let tg_base = spawn_telegram_mock(true, "patelebot_bot", 1).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &tg_base);

    let tmp = TempDir::new().unwrap();
    let (state, creds_path) = state_with_creds(&tmp, AuthState::disabled());
    let mut creds = telegram_creds();
    creds.telegram.as_mut().unwrap().require_mention = true;
    credentials::save(&creds_path, &creds).unwrap();
    let addr = spawn_app(state).await;

    let r = client()
        .put(format!("http://{addr}/api/v1/config/im/telegram"))
        .json(&serde_json::json!({"bot_token": "222:rotated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{:?}", r.text().await);
    let saved = credentials::load(Some(&creds_path)).unwrap();
    assert_eq!(saved.telegram.as_ref().unwrap().bot_token, "222:rotated");
    assert!(
        saved.telegram.as_ref().unwrap().require_mention,
        "a token change must not reset the switch"
    );

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
}

/// A regular user reads and flips the switch of their OWN bot through the
/// same shapes the owner has; nobody else's bot moves, and a token change
/// keeps it.
#[tokio::test]
#[serial]
async fn a_tenant_reads_and_flips_the_require_mention_switch_of_their_own_bot() {
    use patelebot_core::tenants::{TenantRegistry, TenantTelegram};
    let tg_base = spawn_telegram_mock(true, "alice_bot", 1).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &tg_base);

    let tmp = TempDir::new().unwrap();
    let paths = fake_paths(tmp.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    let users = paths.users_dir();
    let mut reg = TenantRegistry::default();
    let alice = reg.add("alice");
    let bob = reg.add("bob");
    reg.set_telegram(
        &alice.id,
        Some(TenantTelegram {
            bot_token: "111:alice-secret".into(),
            allowed_chat_ids: vec!["42".into()],
            require_mention: false,
        }),
    );
    reg.save(&users).unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn_app(state).await;
    let alice_auth = format!("Bearer patelebot:{}", alice.web_token);
    let admin_auth = format!("Bearer patelebot:{TOKEN_HEX}");

    // She can read her own bot — masked, same shape as the owner's read.
    let me: Value = client()
        .get(format!("http://{addr}/api/v1/me/im"))
        .header("Authorization", &alice_auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(me["telegram"]["chat_id_count"], 1, "{me}");
    // The saved allowlist comes back too: the allowlist PUTs replace the whole
    // list, so the card has to start from what is already bound.
    assert_eq!(
        me["telegram"]["allowed_chat_ids"],
        serde_json::json!(["42"])
    );
    assert_eq!(me["telegram"]["configured"], true);
    assert_eq!(me["telegram"]["require_mention"], false);
    let body = me.to_string();
    assert!(!body.contains("alice-secret"), "no secret in the read");

    // Flip her bot.
    let r = client()
        .put(format!(
            "http://{addr}/api/v1/me/im/telegram/require-mention"
        ))
        .header("Authorization", &alice_auth)
        .json(&serde_json::json!({"require_mention": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let v: Value = r.json().await.unwrap();
    assert_eq!(v["platform"], "telegram");
    assert_eq!(v["require_mention"], true);
    let reg = TenantRegistry::load(&users);
    let a = reg.by_id(&alice.id).unwrap();
    assert!(a.telegram.as_ref().unwrap().require_mention);
    assert_eq!(a.telegram.as_ref().unwrap().bot_token, "111:alice-secret");
    assert!(
        reg.by_id(&bob.id).unwrap().telegram.is_none(),
        "bob has no bot and stayed that way"
    );

    // A token change keeps it (validated against the mock).
    let r = client()
        .put(format!("http://{addr}/api/v1/me/im"))
        .header("Authorization", &alice_auth)
        .json(&serde_json::json!({"telegram_bot_token": "222:rotated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "{:?}", r.text().await);
    let reg = TenantRegistry::load(&users);
    let a = reg.by_id(&alice.id).unwrap();
    assert_eq!(a.telegram.as_ref().unwrap().bot_token, "222:rotated");
    assert!(
        a.telegram.as_ref().unwrap().require_mention,
        "a token change must not reset the switch"
    );

    // Bob has no Telegram bot: refused, not silently created. A typo too.
    let bob_auth = format!("Bearer patelebot:{}", bob.web_token);
    let r = client()
        .put(format!(
            "http://{addr}/api/v1/me/im/telegram/require-mention"
        ))
        .header("Authorization", &bob_auth)
        .json(&serde_json::json!({"require_mention": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = client()
        .put(format!(
            "http://{addr}/api/v1/me/im/discord/require-mention"
        ))
        .header("Authorization", &alice_auth)
        .json(&serde_json::json!({"require_mention": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);

    // The owner's bot is the global one: the tenant endpoints say so.
    for method_url in [
        ("GET", format!("http://{addr}/api/v1/me/im")),
        (
            "PUT",
            format!("http://{addr}/api/v1/me/im/telegram/require-mention"),
        ),
    ] {
        let req = match method_url.0 {
            "GET" => client().get(&method_url.1),
            _ => client()
                .put(&method_url.1)
                .json(&serde_json::json!({"require_mention": true})),
        };
        let r = req
            .header("Authorization", &admin_auth)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400, "{}", method_url.1);
    }

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
}

// --------------------------------------------------------------------------
// Web-token gate
// --------------------------------------------------------------------------

#[tokio::test]
async fn config_im_requires_web_token() {
    let tmp = TempDir::new().unwrap();
    let (state, _) = state_with_creds(&tmp, AuthState::enabled(TOKEN_HEX.into()));
    let addr = spawn_app(state).await;

    // No Authorization header → 401 on the GET.
    let resp = client()
        .get(format!("http://{addr}/api/v1/config/im"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        401,
        "config/im must sit behind the web-token gate"
    );

    // With the bearer token → 200.
    let client = client();
    let ok = client
        .get(format!("http://{addr}/api/v1/config/im"))
        .header("Authorization", format!("Bearer patelebot:{TOKEN_HEX}"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
}
