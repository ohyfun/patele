//! Telegram provider retry/rate-limit/error-path tests against a local mock
//! Bot API server (HTTP 429 with retry_after, 5xx retries, non-retryable 400).
//!
//! Kept as an integration test so the `PATELEBOT_TELEGRAM_API_BASE` env
//! override is process-local (the workspace forbids env mutation in lib unit
//! tests).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use patelebot_im::transport::providers::telegram::TelegramChannel;
use patelebot_im::transport::{Channel, SendMessage};

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::{Mutex as StdMutex, OnceLock};
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

async fn spawn_tg_mock(responses: Vec<(u16, &'static str)>) -> (String, Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits2 = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let idx = hits2.fetch_add(1, Ordering::SeqCst);
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while let Ok(n) = sock.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                    let cl = headers
                        .lines()
                        .find_map(|l| {
                            l.strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= pos + 4 + cl {
                        break;
                    }
                }
            }
            let (code, body) = responses.get(idx).copied().unwrap_or((500, "{}"));
            let status = match code {
                200 => "200 OK",
                429 => "429 Too Many Requests",
                400 => "400 Bad Request",
                _ => "500 Internal Server Error",
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), hits)
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn telegram_send_retries_on_rate_limit_and_5xx_but_not_400() {
    let _g = env_lock();
    // 1) 429 with retry_after=0 → retried, then succeeds.
    let (base, hits) = spawn_tg_mock(vec![
        (429, r#"{"ok":false,"parameters":{"retry_after":0}}"#),
        (200, r#"{"ok":true,"result":{"message_id":42}}"#),
    ])
    .await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);
    let ch = TelegramChannel::new("TOKEN".into(), vec!["1".into()]);
    let id = ch.send(&SendMessage::new("hi", "1")).await.unwrap();
    assert_eq!(id.as_deref(), Some("42"));
    assert_eq!(hits.load(Ordering::SeqCst), 2);

    // 2) 5xx exhausted after 3 attempts → Err mentioning 500.
    let (base, hits) = spawn_tg_mock(vec![(500, "{}"), (500, "{}"), (500, "{}")]).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);
    let ch = TelegramChannel::new("TOKEN".into(), vec!["1".into()]);
    let err = ch.send(&SendMessage::new("hi", "1")).await.unwrap_err();
    assert!(err.to_string().contains("500"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 3);

    // 3) non-retryable 400 → fails immediately, single request.
    let (base, hits) = spawn_tg_mock(vec![(400, r#"{"ok":false,"description":"bad"}"#)]).await;
    std::env::set_var("PATELEBOT_TELEGRAM_API_BASE", &base);
    let ch = TelegramChannel::new("TOKEN".into(), vec!["1".into()]);
    let err = ch.send(&SendMessage::new("hi", "1")).await.unwrap_err();
    assert!(err.to_string().contains("400"), "{err}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    std::env::remove_var("PATELEBOT_TELEGRAM_API_BASE");
    tokio::time::sleep(Duration::from_millis(10)).await;
}
