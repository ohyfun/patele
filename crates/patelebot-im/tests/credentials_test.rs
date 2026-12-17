//! Credentials reader integration tests.

use patelebot_im::credentials::{load, save, Credentials, TelegramCreds};
use tempfile::TempDir;

#[test]
fn missing_file_returns_default() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("none.json");
    let c = load(Some(&path)).unwrap();
    assert!(c.telegram.is_none());
}

#[test]
fn round_trip_telegram() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("c.json");
    let original = Credentials {
        telegram: Some(TelegramCreds {
            bot_token: "TG:abc".into(),
            allowed_chat_ids: vec!["1".into(), "2".into()],
            require_mention: false,
        }),
    };
    save(&path, &original).unwrap();
    let back = load(Some(&path)).unwrap();
    assert_eq!(back, original);
}

/// `require_mention` is the same switch on every IM and defaults to OFF
/// (answer everything) when the key is absent — an existing credentials file
/// keeps behaving as it did — and survives a save/load when on.
#[test]
fn require_mention_defaults_off_and_round_trips() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("c.json");
    std::fs::write(&path, r#"{"telegram":{"bot_token":"t"}}"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&path).unwrap().permissions();
        p.set_mode(0o600);
        std::fs::set_permissions(&path, p).unwrap();
    }
    let mut c = load(Some(&path)).unwrap();
    assert!(!c.telegram.as_ref().unwrap().require_mention);

    c.telegram.as_mut().unwrap().require_mention = true;
    save(&path, &c).unwrap();
    let back = load(Some(&path)).unwrap();
    assert!(back.telegram.unwrap().require_mention);
}

#[test]
fn empty_object_parses_to_default() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("c.json");
    std::fs::write(&path, "{}").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = std::fs::metadata(&path).unwrap().permissions();
        p.set_mode(0o600);
        std::fs::set_permissions(&path, p).unwrap();
    }
    let c = load(Some(&path)).unwrap();
    assert_eq!(c, Credentials::default());
}
