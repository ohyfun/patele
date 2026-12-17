//! `~/.patelebot/preferences.toml` integration tests.

use std::fs;

use patelebot_core::preferences::{
    self, load, load_or_default, preferences_path, save, Preferences,
};
use tempfile::TempDir;

#[test]
fn load_default_when_file_absent() {
    let tmp = TempDir::new().unwrap();
    let prefs = load(tmp.path()).expect("load missing file should not error");
    assert_eq!(prefs, Preferences::default());
    assert!(prefs.check_for_update);
}

#[test]
fn save_round_trip_preserves_values() {
    let tmp = TempDir::new().unwrap();
    let prefs = Preferences {
        check_for_update: false,
    };

    save(tmp.path(), &prefs).expect("save round-trip");
    let back = load(tmp.path()).expect("re-load round-trip");
    assert_eq!(back, prefs);

    let raw = fs::read_to_string(preferences_path(tmp.path())).unwrap();
    assert!(raw.contains("check_for_update = false"), "{raw}");
}

#[test]
fn old_vendor_fallback_keys_are_ignored_without_error() {
    // Upgraders may still have a preferences.toml carrying the removed
    // `[fallback]` table; loading must keep working (unknown fields ignored)
    // and default `check_for_update` on.
    let tmp = TempDir::new().unwrap();
    let path = preferences_path(tmp.path());
    fs::write(
        &path,
        "[fallback]\non_claude_quota = \"codex\"\n\n[fallback.codex]\nenabled_for_roles = [\"critic\"]\n",
    )
    .unwrap();
    let prefs = load(tmp.path()).expect("legacy preferences must still load");
    assert_eq!(prefs, Preferences::default());
}

#[test]
fn missing_file_graceful_via_load_or_default() {
    let tmp = TempDir::new().unwrap();
    let prefs = load_or_default(tmp.path());
    assert_eq!(prefs, Preferences::default());
}

#[test]
fn invalid_toml_graceful_via_load_or_default() {
    let tmp = TempDir::new().unwrap();
    let path = preferences_path(tmp.path());
    fs::write(&path, b"this is = = not = valid").unwrap();
    assert!(load(tmp.path()).is_err());
    let prefs = load_or_default(tmp.path());
    assert_eq!(prefs, Preferences::default());
}

#[test]
fn preferences_path_lives_at_root_preferences_toml() {
    let tmp = TempDir::new().unwrap();
    let path = preferences::preferences_path(tmp.path());
    assert_eq!(path, tmp.path().join("preferences.toml"));
}
