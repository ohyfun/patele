//! V0.6.0 Wave 2 F117 — IM onboarding flows.
//!
//! Each platform exposes a single async entry point that:
//! 1. validates the bot token (`getMe`-equivalent),
//! 2. long-polls for the first incoming message to capture the
//!    `chat_id` of the user the credentials should be bound to,
//! 3. returns a typed credential record.
//!
//! Persisting the result is the caller's responsibility — see
//! [`crate::credentials::save`].
//!
//! ## HTTP transport
//!
//! Uses `reqwest` with rustls. The base URL is parameterized so
//! integration tests can point at a local mock server (no real
//! Telegram call required for `cargo test`).

use serde::Deserialize;
use thiserror::Error;

use crate::credentials::TelegramCreds;

/// HTTP client for one IM platform's API base. A loopback base (a test mock)
/// bypasses any configured HTTP proxy so `cargo test` never leaves the box.
pub(crate) fn client_for_api_base(
    api_base: &str,
    timeout: std::time::Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    let builder = reqwest::Client::builder().timeout(timeout);
    let builder = if api_base_is_loopback(api_base) {
        builder.no_proxy()
    } else {
        builder
    };
    builder.build()
}

fn api_base_is_loopback(api_base: &str) -> bool {
    let Some(host) = reqwest::Url::parse(api_base)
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

/// Wrapper around [`TelegramCreds`] that carries the `bot_username`
/// returned by `getMe` for the skill UX ("在 TG 找 @xxx"). Kept off
/// the on-disk [`TelegramCreds`] struct so credentials.json stays
/// minimal (per imd's reply: "don't add bot_username to TelegramCreds
/// because that's the on-disk schema").
#[derive(Debug, Clone, PartialEq)]
pub struct TelegramSetupResult {
    /// The validated bot token plus the owner `chat_id` captured by the
    /// long-poll — exactly the on-disk [`TelegramCreds`] shape, ready to
    /// merge into the credentials document.
    pub creds: TelegramCreds,
    /// Bot handle from `getMe`, including leading `@`.
    pub bot_username: String,
}

/// Default Telegram Bot API root.
pub const TELEGRAM_API_BASE: &str = "https://api.telegram.org";

/// Errors returned by the onboarding flows.
#[derive(Debug, Error)]
pub enum OnboardingError {
    /// The underlying `reqwest` HTTP call (getMe / getUpdates) failed —
    /// DNS, TLS, connect, or read timeout.
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    /// The platform API answered but refused the call (Telegram
    /// `ok: false`); the `String` names the
    /// platform + method and carries the upstream reason (e.g. an invalid
    /// bot token on `getMe` / `auth.test`).
    #[error("IM platform API rejected the call: {0}")]
    ApiNotOk(String),
    /// The long-poll window elapsed without the owner sending a message,
    /// so no `chat_id` could be captured.
    #[error("polled {seconds}s with no incoming message — please DM the bot and retry")]
    NoIncomingMessage {
        /// The poll budget (seconds) that was exhausted.
        seconds: u64,
    },
    /// A platform response decoded but was missing a field the flow needs
    /// (e.g. `getMe.result`, `auth.test.user_id`); the `String` describes
    /// what was absent.
    #[error("malformed IM platform response: {0}")]
    BadResponse(String),
}

/// Public entry point used by `/patelebot-im-setup`.
///
/// Calls Telegram's `getMe` to verify the token + capture bot
/// username, then long-polls `getUpdates` until the user sends the
/// first message (typically `"hello"`) to capture their `chat_id`.
///
/// `poll_seconds` bounds the long-poll window (skill prompts the user
/// to DM the bot during this window).
pub async fn telegram_setup(
    token: &str,
    poll_seconds: u64,
) -> Result<TelegramSetupResult, OnboardingError> {
    telegram_setup_with_base(token, poll_seconds, TELEGRAM_API_BASE).await
}

/// Test-friendly variant that lets callers override the API base.
///
/// Composed from the two reusable steps below so the CLI keeps its
/// one-shot "validate + capture chat_id" flow while the web config
/// backend (F4) can call the steps independently (validate the token on
/// `PUT`, then poll for the `chat_id` in a separate background task).
pub async fn telegram_setup_with_base(
    token: &str,
    poll_seconds: u64,
    api_base: &str,
) -> Result<TelegramSetupResult, OnboardingError> {
    // Step 1: getMe — token validation + bot username capture.
    let bot_username = telegram_validate_token_with_base(token, api_base).await?;
    // Step 2: getUpdates long-poll for first chat_id.
    let owner_chat_id = telegram_poll_chat_id_with_base(token, api_base, poll_seconds).await?;

    Ok(TelegramSetupResult {
        creds: TelegramCreds {
            bot_token: token.into(),
            allowed_chat_ids: vec![owner_chat_id.to_string()],
            require_mention: false,
        },
        bot_username,
    })
}

/// Step 1 of the Telegram flow, exposed for reuse: validate the bot token
/// via `getMe` and return the bot handle (incl. leading `@`). A `200` with
/// `ok: false` (e.g. an invalid token) surfaces as
/// [`OnboardingError::ApiNotOk`]; a `200` missing the `result` block is
/// [`OnboardingError::BadResponse`]. No long-poll — returns immediately.
///
/// The web config backend calls this on `PUT /config/im/telegram` to fail
/// a bad token before it ever lands on disk.
pub async fn telegram_validate_token_with_base(
    token: &str,
    api_base: &str,
) -> Result<String, OnboardingError> {
    // getMe is a single short request; a 30s budget is plenty and avoids
    // the long-poll timeout the combined flow uses.
    let client = client_for_api_base(api_base, std::time::Duration::from_secs(30))?;
    let me: GetMeResponse = client
        .get(format!("{api_base}/bot{token}/getMe"))
        .send()
        .await?
        .json()
        .await?;
    if !me.ok {
        return Err(OnboardingError::ApiNotOk("Telegram getMe".into()));
    }
    let bot_user = me
        .result
        .ok_or_else(|| OnboardingError::BadResponse("getMe.result missing".into()))?;
    Ok(format!("@{}", bot_user.username))
}

/// Step 2 of the Telegram flow, exposed for reuse: long-poll `getUpdates`
/// until the owner DMs the bot, capturing their `chat_id`. Times out as
/// [`OnboardingError::NoIncomingMessage`] after `poll_seconds`.
///
/// The web config backend calls this from a background task (the
/// `POST .../chat-id/start` → `GET .../chat-id` async capture), so it
/// builds its own client (rather than borrowing the combined flow's).
pub async fn telegram_poll_chat_id_with_base(
    token: &str,
    api_base: &str,
    poll_seconds: u64,
) -> Result<i64, OnboardingError> {
    let client = client_for_api_base(api_base, std::time::Duration::from_secs(poll_seconds + 10))?;
    poll_first_chat_id(&client, token, api_base, poll_seconds).await
}

async fn poll_first_chat_id(
    client: &reqwest::Client,
    token: &str,
    api_base: &str,
    poll_seconds: u64,
) -> Result<i64, OnboardingError> {
    // Telegram's long-poll cap is 50s per request; loop until we either
    // capture a message or exhaust the user-provided budget.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(poll_seconds);
    let mut last_update_id: Option<i64> = None;

    while std::time::Instant::now() < deadline {
        let remaining = deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_secs();
        let timeout = remaining.clamp(1, 50);
        let mut url = format!("{api_base}/bot{token}/getUpdates?timeout={timeout}");
        if let Some(off) = last_update_id {
            url.push_str(&format!("&offset={}", off + 1));
        }

        let resp: GetUpdatesResponse = client.get(&url).send().await?.json().await?;
        if !resp.ok {
            return Err(OnboardingError::ApiNotOk("Telegram getUpdates".into()));
        }
        for upd in resp.result.iter() {
            last_update_id = Some(upd.update_id);
            if let Some(msg) = &upd.message {
                return Ok(msg.chat.id);
            }
        }
    }
    Err(OnboardingError::NoIncomingMessage {
        seconds: poll_seconds,
    })
}

// --- Telegram wire types (minimal subset) ----------------------------

#[derive(Debug, Deserialize)]
struct GetMeResponse {
    ok: bool,
    result: Option<BotUser>,
}

#[derive(Debug, Deserialize)]
struct BotUser {
    username: String,
}

#[derive(Debug, Deserialize)]
struct GetUpdatesResponse {
    ok: bool,
    #[serde(default)]
    result: Vec<Update>,
}

#[derive(Debug, Deserialize)]
struct Update {
    update_id: i64,
    #[serde(default)]
    message: Option<Message>,
}

#[derive(Debug, Deserialize)]
struct Message {
    chat: Chat,
}

#[derive(Debug, Deserialize)]
struct Chat {
    id: i64,
}
