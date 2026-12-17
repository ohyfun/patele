//! Migration and compatibility fixtures for the Pi-only / Telegram-only fork.
//!
//! Covers:
//! 1. Legacy `~/.ccteam` home copy (idempotent, never overwrites).
//! 2. Removed vendor/channel fields in `config.yaml` and IM credentials:
//!    ignored by the loader (no panic) and surfaced by the scanner for doctor.
//! 3. Old `progress.jsonl` rows referencing removed vendors stay readable.

use std::path::PathBuf;

use patelebot_core::{config, migration, progress, PatelebotPaths};

fn tmpdir(tag: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "patelebot_migcompat_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&base).unwrap();
    base
}

#[test]
fn legacy_ccteam_home_is_copied_without_overwriting() {
    let sandbox = tmpdir("legacy");
    let fake_home = sandbox.join("home");
    let legacy = fake_home.join(".ccteam");
    let active = fake_home.join(".patelebot");
    std::fs::create_dir_all(legacy.join("secrets")).unwrap();
    std::fs::write(legacy.join("config.yaml"), "projects: []\n").unwrap();
    std::fs::write(legacy.join("secrets").join("web-token"), "legacy-token").unwrap();
    std::fs::create_dir_all(&active).unwrap();
    std::fs::write(active.join("config.yaml"), "projects: []\n# keep me\n").unwrap();

    let prior_home = std::env::var_os("HOME");
    std::env::set_var("HOME", &fake_home);

    let report = migration::migrate_legacy_home(&active).unwrap();
    assert_eq!(report.legacy_root, legacy);
    assert!(report.skipped_existing.contains(&"config.yaml".to_string()));
    assert!(report.copied.contains(&"secrets".to_string()));
    assert_eq!(
        std::fs::read_to_string(active.join("config.yaml")).unwrap(),
        "projects: []\n# keep me\n",
        "existing active config must never be overwritten"
    );
    assert_eq!(
        std::fs::read_to_string(active.join("secrets").join("web-token")).unwrap(),
        "legacy-token"
    );
    assert!(migration::detect_legacy_home(&active).is_some());

    // Idempotent: second run copies nothing.
    let second = migration::migrate_legacy_home(&active).unwrap();
    assert!(second.copied.is_empty());

    match prior_home {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    let _ = std::fs::remove_dir_all(&sandbox);
}

#[test]
fn removed_vendor_and_channel_fields_are_ignored_and_reported() {
    let root = tmpdir("fields");
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "projects: []\nclaude_account: personal\nbudgets:\n  claude:\n    max_cost_usd_per_24h: 5.0\n  pi:\n    max_cost_usd_per_24h: 3.0\n",
    )
    .unwrap();
    std::fs::write(
        root.join("secrets").join("im-credentials.json"),
        r#"{"telegram":{"bot_token":"t"},"slack":{"bot_token":"s"}}"#,
    )
    .unwrap();

    // Loader tolerates unknown fields (no panic / no parse error).
    let cfg = config::load(&root).expect("config with removed fields must still load");
    assert!(cfg.projects.is_empty());

    let hits = migration::scan_removed_config_fields(&root);
    let keys: Vec<String> = hits
        .iter()
        .map(|h| format!("{}:{}", h.file, h.key_path))
        .collect();
    assert!(
        keys.iter().any(|k| k.contains("claude_account")),
        "{keys:?}"
    );
    assert!(
        keys.iter().any(|k| k.contains("budgets.claude")),
        "{keys:?}"
    );
    assert!(
        keys.iter()
            .any(|k| k.contains("secrets/im-credentials.json:slack")),
        "{keys:?}"
    );
    assert!(
        !keys.iter().any(|k| k.contains("budgets.pi")),
        "pi fields are legal and must not be reported: {keys:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn old_progress_rows_with_removed_vendors_stay_readable() {
    let root = tmpdir("events");
    let paths = PatelebotPaths {
        root: root.join("home"),
        projects_root: root.join("projects"),
    };
    std::fs::create_dir_all(paths.progress_dir()).unwrap();
    let file = paths.progress_jsonl("demo");
    std::fs::write(
        &file,
        "{\"type\":\"agent_spawn\",\"vendor\":\"claude\",\"slug\":\"demo\"}\n\
         {\"type\":\"agent_spawn\",\"vendor\":\"dsh\",\"slug\":\"demo\"}\n\
         {\"type\":\"agent_spawn\",\"vendor\":\"pi\",\"slug\":\"demo\"}\n",
    )
    .unwrap();

    let events = progress::read_all_events(&file).expect("old vendor rows must not fail parsing");
    assert_eq!(events.len(), 3);
    assert_eq!(progress::event_sid(&events[2]), None);
    let _ = std::fs::remove_dir_all(&root);
}
