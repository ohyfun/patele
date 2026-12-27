//! V0.4.2 F74 — one-shot migrations.
//!
//! `migrate_v041_to_v042` consolidates two pieces of V0.4.1 state into
//! the V0.4.2 single config file:
//!
//! 1. Every project under `paths.projects_root` with a parseable
//!    `.patele/state.json` is appended to `config.yaml::projects[]`.
//!    Slugs already in the registry are left alone (idempotent on
//!    re-run).
//! 2. `~/.patele/watchdog.yaml` is folded into `config.yaml::watchdog`
//!    if present, and the old file is renamed to
//!    `watchdog.yaml.migrated` so a future re-run is a no-op.
//!
//! V0.4.6 F83 adds [`migrate_workflow_to_patele_dir`], a separate
//! one-shot migration that moves `<project>/workflow.yaml` (V0.4.0–
//! V0.4.5 legacy location) to `<project>/.patele/workflow.yaml`
//! (V0.4.6+ canonical) for every project registered in
//! `config.yaml::projects[]`.
//!
//! Returns a [`MigrationReport`] describing what was changed so the
//! `patele doctor` callsite can print a human-readable summary.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::config::{self, ProjectEntry};
use crate::paths::PatelePaths;
use crate::state::ProjectState;
use crate::watchdog;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MigrationReport {
    /// Slugs newly appended to `config.yaml::projects[]`.
    pub registered_slugs: Vec<String>,
    /// Slugs that were already in the registry — no-op for them.
    pub already_registered: Vec<String>,
    /// `.patele/state.json` dirs scanned but skipped (corrupt /
    /// missing fields).
    pub skipped_paths: Vec<PathBuf>,
    /// `true` iff `watchdog.yaml` existed and was folded into
    /// `config.yaml::watchdog`.
    pub watchdog_folded: bool,
    /// Where the previous `watchdog.yaml` was renamed to (only set
    /// when `watchdog_folded == true`).
    pub watchdog_archived_at: Option<PathBuf>,
}

/// Fold V0.4.1 state files into V0.4.2 `~/.patele/config.yaml`.
/// Idempotent — re-runs over a fully-migrated home are a no-op
/// (everything reported as `already_registered`, `watchdog_folded =
/// false`).
pub fn migrate_v041_to_v042(paths: &PatelePaths) -> Result<MigrationReport> {
    let mut report = MigrationReport::default();

    // -- Part 1: projects[] migration ---------------------------------
    let mut cfg = config::load(&paths.root).context("load config.yaml before migration")?;
    let known: std::collections::HashSet<String> =
        cfg.projects.iter().map(|p| p.slug.clone()).collect();

    if paths.projects_root.is_dir() {
        let mut entries: Vec<_> = std::fs::read_dir(&paths.projects_root)
            .with_context(|| format!("read_dir {}", paths.projects_root.display()))?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Some(slug) = entry.file_name().to_str().map(String::from) else {
                continue;
            };
            let state_path = entry.path().join(".patele").join("state.json");
            if !state_path.exists() {
                continue;
            }
            if known.contains(&slug) {
                report.already_registered.push(slug);
                continue;
            }
            let state = match ProjectState::load(&state_path) {
                Ok(s) => s,
                Err(_) => {
                    report.skipped_paths.push(state_path);
                    continue;
                }
            };
            cfg.projects.push(ProjectEntry {
                slug: state.slug.clone(),
                path: entry.path(),
                host: crate::config::default_project_host(),
                remote_slug: None,
                remote_path: None,
                team: state.team.clone(),
                installed_at: state.created_at,
            });
            report.registered_slugs.push(state.slug);
        }
    }

    // -- Part 2: watchdog.yaml fold -----------------------------------
    let watchdog_path = paths.root.join(watchdog::WATCHDOG_CONFIG_FILENAME);
    if watchdog_path.exists() && cfg.watchdog.is_none() {
        let parsed = watchdog::load_config_at(&watchdog_path)
            .with_context(|| format!("parse {}", watchdog_path.display()))?;
        cfg.watchdog = Some(parsed);
        report.watchdog_folded = true;
    }

    // Persist only when something changed (touching the file rotates
    // the .bak even for a no-op, which is wasteful on a fresh box).
    let changed = !report.registered_slugs.is_empty() || report.watchdog_folded;
    if changed {
        config::save(&paths.root, &cfg).context("save migrated config.yaml")?;
    }

    // Rename watchdog.yaml AFTER the config save so a crash leaves the
    // user one of {old file, new file}, never neither.
    if report.watchdog_folded {
        let archived = watchdog_path.with_extension("yaml.migrated");
        std::fs::rename(&watchdog_path, &archived).with_context(|| {
            format!(
                "rename {} → {}",
                watchdog_path.display(),
                archived.display(),
            )
        })?;
        report.watchdog_archived_at = Some(archived);
    }

    Ok(report)
}

/// Render a `MigrationReport` to a stable human-readable block. Used
/// by `patele doctor --migrate-v041-to-v042`.
pub fn render_migration_report(report: &MigrationReport) -> String {
    let mut out = String::from("patele doctor --migrate-v041-to-v042\n\n");
    out.push_str(&format!(
        "  newly registered:    {} project(s)\n",
        report.registered_slugs.len()
    ));
    for slug in &report.registered_slugs {
        out.push_str(&format!("                       - {slug}\n"));
    }
    out.push_str(&format!(
        "  already registered:  {}\n",
        report.already_registered.len()
    ));
    out.push_str(&format!(
        "  skipped (corrupt):   {}\n",
        report.skipped_paths.len()
    ));
    for path in &report.skipped_paths {
        out.push_str(&format!("                       - {}\n", path.display()));
    }
    out.push_str(&format!(
        "  watchdog.yaml:       {}\n",
        if report.watchdog_folded {
            "folded into config.yaml"
        } else {
            "no change"
        },
    ));
    if let Some(p) = &report.watchdog_archived_at {
        out.push_str(&format!("  archived at:         {}\n", p.display()));
    }
    out.push_str(&format!("  config.yaml:         {}\n", "updated"));
    out.push_str("\nrerun is safe — already-registered slugs are skipped.\n");
    out
}

// --------------------------------------------------------------------
// V0.4.6 F83 — workflow.yaml → .patele/workflow.yaml migration
// --------------------------------------------------------------------

/// Per-project outcome of [`migrate_workflow_to_patele_dir`].
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowMigrationReport {
    pub slug: String,
    pub project_path: PathBuf,
    pub action: WorkflowMigrationAction,
}

/// What happened for one project during F83 migration.
///
/// - `Moved`: root `workflow.yaml` existed, `.patele/workflow.yaml`
///   did not → file was moved (or, in dry-run, would be).
/// - `AlreadyAtPateleDir`: only `.patele/workflow.yaml` exists — already
///   on the canonical layout, nothing to do.
/// - `NoWorkflow`: neither location has a `workflow.yaml` — likely a
///   V0.3 legacy project that never adopted the V0.4.0 schema. Reported
///   but skipped.
/// - `ConflictBothPresent`: both root and `.patele/` versions exist —
///   fail-safe, leaves both untouched so the user can pick a winner. No
///   `--apply` will resolve this; user must `rm` one by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowMigrationAction {
    Moved { dry_run: bool },
    AlreadyAtPateleDir,
    NoWorkflow,
    ConflictBothPresent,
}

/// V0.4.6 F83: move every registered project's root `workflow.yaml`
/// into `<project>/.patele/workflow.yaml`.
///
/// Behavior per project (driven by `config.yaml::projects[]`):
///
/// | root `workflow.yaml` | `.patele/workflow.yaml` | action |
/// |---|---|---|
/// | yes  | no  | move root → `.patele/` (or dry-run preview) |
/// | no   | yes | `AlreadyAtPateleDir` (no-op)                |
/// | no   | no  | `NoWorkflow` (reported, no-op)              |
/// | yes  | yes | `ConflictBothPresent` (fail-safe, no-op)    |
///
/// `dry_run = true` reports without touching the filesystem (the move
/// branch still returns [`WorkflowMigrationAction::Moved`] but with
/// `dry_run: true` so callers can render "would move ..." text).
///
/// Idempotent — re-running after a successful migration reports every
/// project as `AlreadyAtPateleDir`.
pub fn migrate_workflow_to_patele_dir(
    paths: &PatelePaths,
    dry_run: bool,
) -> Result<Vec<WorkflowMigrationReport>> {
    let cfg = config::load(&paths.root).context("load config.yaml")?;
    let mut reports = Vec::with_capacity(cfg.projects.len());

    for entry in &cfg.projects {
        let root_yaml = entry.path.join("workflow.yaml");
        let patele_dir = entry.path.join(".patele");
        let nested_yaml = patele_dir.join("workflow.yaml");

        let action = match (root_yaml.is_file(), nested_yaml.is_file()) {
            (true, true) => WorkflowMigrationAction::ConflictBothPresent,
            (false, true) => WorkflowMigrationAction::AlreadyAtPateleDir,
            (false, false) => WorkflowMigrationAction::NoWorkflow,
            (true, false) => {
                if !dry_run {
                    std::fs::create_dir_all(&patele_dir)
                        .with_context(|| format!("create {} for F83 move", patele_dir.display()))?;
                    std::fs::rename(&root_yaml, &nested_yaml).with_context(|| {
                        format!("rename {} → {}", root_yaml.display(), nested_yaml.display(),)
                    })?;
                }
                WorkflowMigrationAction::Moved { dry_run }
            }
        };
        reports.push(WorkflowMigrationReport {
            slug: entry.slug.clone(),
            project_path: entry.path.clone(),
            action,
        });
    }
    Ok(reports)
}

/// Render a `Vec<WorkflowMigrationReport>` to a stable human-readable
/// block. Used by `patele doctor --migrate-workflow-to-patele-dir`.
pub fn render_workflow_migration_report(
    reports: &[WorkflowMigrationReport],
    dry_run: bool,
) -> String {
    let header = if dry_run {
        "patele doctor --migrate-workflow-to-patele-dir (dry-run)\n\n"
    } else {
        "patele doctor --migrate-workflow-to-patele-dir --apply\n\n"
    };
    let mut out = String::from(header);

    if reports.is_empty() {
        out.push_str("  no projects registered in config.yaml — nothing to migrate.\n");
        return out;
    }

    let mut moved = 0usize;
    let mut already = 0usize;
    let mut no_workflow = 0usize;
    let mut conflicts = 0usize;
    for r in reports {
        let prefix = format!("  - {} ({})", r.slug, r.project_path.display());
        match &r.action {
            WorkflowMigrationAction::Moved { dry_run: true } => {
                out.push_str(&format!("{prefix}: would move workflow.yaml → .patele/\n"));
                moved += 1;
            }
            WorkflowMigrationAction::Moved { dry_run: false } => {
                out.push_str(&format!("{prefix}: moved workflow.yaml → .patele/\n"));
                moved += 1;
            }
            WorkflowMigrationAction::AlreadyAtPateleDir => {
                out.push_str(&format!("{prefix}: already at .patele/ (no-op)\n"));
                already += 1;
            }
            WorkflowMigrationAction::NoWorkflow => {
                out.push_str(&format!(
                    "{prefix}: no workflow.yaml at either location (no-op)\n"
                ));
                no_workflow += 1;
            }
            WorkflowMigrationAction::ConflictBothPresent => {
                out.push_str(&format!(
                    "{prefix}: CONFLICT — both locations have workflow.yaml; refusing to clobber, \
                     resolve by hand\n"
                ));
                conflicts += 1;
            }
        }
    }
    out.push('\n');
    out.push_str(&format!(
        "  summary: {moved} moved, {already} already-migrated, \
         {no_workflow} without workflow, {conflicts} conflict(s)\n",
    ));
    if dry_run && moved > 0 {
        out.push_str("\nrerun with `--apply` to perform the moves.\n");
    } else if conflicts > 0 {
        out.push_str(
            "\nWARNING: conflict(s) above are not auto-resolved — `rm` the stale copy first.\n",
        );
    } else if !dry_run {
        out.push_str("\nrerun is safe — already-migrated projects are skipped.\n");
    }
    out
}

// -- Legacy per-project `.patelebot` directory -----------------------------

/// Directory name of the pre-rename per-project metadata dir.
pub const LEGACY_PROJECT_DIR: &str = ".patelebot";

/// Adopt a pre-rename `<project>/.patelebot/state.json` into the canonical
/// `<project>/.patele/state.json` when the canonical state is missing.
///
/// The project rename moved new writes to `.patele/`, but existing project
/// directories created by the old binary only have `.patelebot/state.json`.
/// Project listing, ACL checks and `/api/v1/projects/{slug}/files` all read the
/// canonical path, so an unmigrated project showed up as broken and its Files
/// view returned 404 "Project not found". Idempotent and non-destructive: the
/// legacy file is left in place, an existing canonical file is never touched,
/// and a missing legacy file is a no-op.
pub fn adopt_legacy_project_state(project_dir: &Path) -> Result<bool> {
    let legacy = project_dir.join(LEGACY_PROJECT_DIR).join("state.json");
    let target = project_dir.join(".patele").join("state.json");
    if target.exists() || !legacy.is_file() {
        return Ok(false);
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = target.with_file_name(format!(".state.json.migrate-{}-{seq}", std::process::id()));
    std::fs::copy(&legacy, &tmp)
        .with_context(|| format!("copy {} -> {}", legacy.display(), tmp.display()))?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        // A concurrent caller may have won the race; an existing canonical
        // state is a successful adoption.
        if target.is_file() {
            return Ok(false);
        }
        return Err(err)
            .with_context(|| format!("rename {} -> {}", tmp.display(), target.display()));
    }
    Ok(true)
}

/// Adopt legacy project state for every registered project and every direct
/// child of `projects_root`. Called at daemon startup; returns the migrated
/// project directories so the caller can log/count them.
pub fn migrate_legacy_project_states(paths: &PatelePaths) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Ok(cfg) = config::load(&paths.root) {
        for entry in cfg.projects {
            if seen.insert(entry.path.clone()) {
                dirs.push(entry.path);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(&paths.projects_root) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let path = entry.path();
                if seen.insert(path.clone()) {
                    dirs.push(path);
                }
            }
        }
    }
    let mut migrated = Vec::new();
    for dir in dirs {
        if adopt_legacy_project_state(&dir)? {
            migrated.push(dir);
        }
    }
    Ok(migrated)
}

// -- Legacy home (`~/.ccteam`) detection and migration --------------------

/// Directory name of the pre-rename home under the user's `$HOME`.
pub const LEGACY_HOME_DIR: &str = ".ccteam";

/// Return the legacy home path (`~/.ccteam`) when it differs from `active_root`
/// and exists on disk. `None` on a fresh install or when the fork already uses
/// `PATELE_HOME` backed by the same directory.
pub fn detect_legacy_home(active_root: &std::path::Path) -> Option<PathBuf> {
    let legacy = dirs::home_dir()?.join(LEGACY_HOME_DIR);
    if !legacy.is_dir() || legacy == active_root {
        return None;
    }
    Some(legacy)
}

/// Report from [`migrate_legacy_home`]: which top-level entries were copied
/// from the legacy home and which were skipped because the target already had
/// them. Idempotent: a second run copies nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegacyHomeMigrationReport {
    /// Legacy home directory that was read.
    pub legacy_root: PathBuf,
    /// Active (new) home directory that received the entries.
    pub target_root: PathBuf,
    /// Top-level entries copied into `target_root`.
    pub copied: Vec<String>,
    /// Top-level entries skipped because they already existed in `target_root`.
    pub skipped_existing: Vec<String>,
}

/// Copy missing top-level entries from `~/.ccteam` into `active_root`.
/// Never overwrites existing target entries; refuses when there is no legacy
/// home or when the target lives inside the legacy tree.
pub fn migrate_legacy_home(active_root: &std::path::Path) -> Result<LegacyHomeMigrationReport> {
    let legacy = dirs::home_dir()
        .ok_or_else(|| anyhow::anyhow!("could not resolve home directory"))?
        .join(LEGACY_HOME_DIR);
    if !legacy.is_dir() {
        return Ok(LegacyHomeMigrationReport {
            legacy_root: legacy,
            target_root: active_root.to_path_buf(),
            copied: Vec::new(),
            skipped_existing: Vec::new(),
        });
    }
    if active_root == legacy {
        return Ok(LegacyHomeMigrationReport {
            legacy_root: legacy,
            target_root: active_root.to_path_buf(),
            copied: Vec::new(),
            skipped_existing: Vec::new(),
        });
    }
    std::fs::create_dir_all(active_root)
        .with_context(|| format!("create active home {}", active_root.display()))?;

    let mut report = LegacyHomeMigrationReport {
        legacy_root: legacy.clone(),
        target_root: active_root.to_path_buf(),
        copied: Vec::new(),
        skipped_existing: Vec::new(),
    };
    let mut entries: Vec<_> = std::fs::read_dir(&legacy)
        .with_context(|| format!("read_dir {}", legacy.display()))?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name_str) = name.to_str().map(String::from) else {
            continue;
        };
        let target = active_root.join(&name);
        if target.exists() {
            report.skipped_existing.push(name_str);
            continue;
        }
        let src = entry.path();
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            copy_dir_recursive(&src, &target)
                .with_context(|| format!("copy {} -> {}", src.display(), target.display()))?;
        } else {
            std::fs::copy(&src, &target)
                .with_context(|| format!("copy {} -> {}", src.display(), target.display()))?;
        }
        report.copied.push(name_str);
    }
    Ok(report)
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// A key found in an on-disk config/state file that names a removed vendor or
/// IM channel. Reported by `patele doctor` so an upgrade never silently
/// drops settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedFieldHit {
    /// Relative file under the home root (e.g. `config.yaml`).
    pub file: String,
    /// Dotted key path inside that file.
    pub key_path: String,
}

const REMOVED_FIELD_TOKENS: &[&str] = &[
    "claude",
    "codex",
    "grok",
    "opencode",
    "kimi",
    "antigravity",
    "dsh",
    "slack",
    "lark",
    "feishu",
    "discord",
];

fn key_names_removed_surface(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    REMOVED_FIELD_TOKENS.iter().any(|t| lower.contains(t))
}

fn walk_removed_keys(
    file: &str,
    value: &serde_json::Value,
    prefix: &str,
    out: &mut Vec<RemovedFieldHit>,
) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                if key_names_removed_surface(k) {
                    out.push(RemovedFieldHit {
                        file: file.to_string(),
                        key_path: path.clone(),
                    });
                }
                walk_removed_keys(file, v, &path, out);
            }
        }
        serde_json::Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                walk_removed_keys(file, v, &format!("{prefix}[{i}]"), out);
            }
        }
        _ => {}
    }
}

/// Scan the legacy configuration surfaces (`config.yaml`,
/// `secrets/im-credentials.json`) for keys naming removed vendors/channels.
/// The loader itself ignores unknown fields; this scan surfaces them so
/// `doctor` can warn instead of silently dropping a user's settings.
pub fn scan_removed_config_fields(root: &std::path::Path) -> Vec<RemovedFieldHit> {
    let mut hits = Vec::new();
    let mut candidates: Vec<(String, PathBuf, bool)> = vec![
        ("config.yaml".to_string(), config::config_path(root), false),
        (
            "secrets/im-credentials.json".to_string(),
            root.join("secrets").join("im-credentials.json"),
            true,
        ),
    ];
    if let Ok(entries) = std::fs::read_dir(root.join("secrets")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    let rel = format!("secrets/{name}");
                    if !candidates.iter().any(|(f, _, _)| f == &rel) {
                        candidates.push((rel, path, true));
                    }
                }
            }
        }
    }
    for (rel, path, json) in candidates {
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let value: Option<serde_json::Value> = if json {
            serde_json::from_str(&body).ok()
        } else {
            serde_yaml::from_str::<serde_json::Value>(&body).ok()
        };
        if let Some(v) = value {
            walk_removed_keys(&rel, &v, "", &mut hits);
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn paths(tmp: &TempDir) -> PatelePaths {
        PatelePaths {
            root: tmp.path().join(".patele"),
            projects_root: tmp.path().join("projects"),
        }
    }

    fn make_v041_project(paths: &PatelePaths, slug: &str, team: &str) {
        let dir = paths.project_dir(slug);
        std::fs::create_dir_all(paths.project_patele_dir(slug)).unwrap();
        let mut state = ProjectState::initial_for_team(slug.into(), team.into());
        state.tmux_session = format!("patele-{slug}");
        state.save(&paths.project_state(slug)).unwrap();
        // Touch the project dir so paths.project_dir resolves.
        assert!(dir.is_dir());
    }

    #[test]
    fn migrate_appends_every_legacy_project_to_config_yaml() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        make_v041_project(&p, "alpha", "dev");
        make_v041_project(&p, "beta", "research");

        let report = migrate_v041_to_v042(&p).unwrap();
        assert_eq!(report.registered_slugs, vec!["alpha", "beta"]);
        assert!(report.already_registered.is_empty());

        let cfg = config::load(&p.root).unwrap();
        let slugs: Vec<&str> = cfg.projects.iter().map(|e| e.slug.as_str()).collect();
        assert_eq!(slugs, vec!["alpha", "beta"]);
        assert_eq!(cfg.projects[0].team, "dev");
        assert_eq!(cfg.projects[1].team, "research");
    }

    #[test]
    fn migrate_is_idempotent_on_rerun() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        make_v041_project(&p, "alpha", "dev");

        let r1 = migrate_v041_to_v042(&p).unwrap();
        assert_eq!(r1.registered_slugs.len(), 1);
        let r2 = migrate_v041_to_v042(&p).unwrap();
        assert!(r2.registered_slugs.is_empty());
        assert_eq!(r2.already_registered, vec!["alpha"]);
    }

    #[test]
    fn migrate_folds_watchdog_yaml_and_archives_it() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        std::fs::create_dir_all(&p.root).unwrap();
        let watchdog_path = p.root.join(watchdog::WATCHDOG_CONFIG_FILENAME);
        std::fs::write(
            &watchdog_path,
            "notify_on_cycle_count: 5\nnotify_mode: verbose\n",
        )
        .unwrap();

        let report = migrate_v041_to_v042(&p).unwrap();
        assert!(report.watchdog_folded);
        assert!(report.watchdog_archived_at.is_some());

        let cfg = config::load(&p.root).unwrap();
        let w = cfg.watchdog.expect("watchdog folded");
        assert_eq!(w.notify_on_cycle_count, 5);
        assert!(matches!(w.notify_mode, watchdog::NotifyMode::Verbose));

        assert!(
            !watchdog_path.exists(),
            "old watchdog.yaml must be archived"
        );
        let archived = watchdog_path.with_extension("yaml.migrated");
        assert!(archived.is_file());
    }

    #[test]
    fn migrate_skips_watchdog_fold_when_config_already_has_watchdog() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        std::fs::create_dir_all(&p.root).unwrap();
        // Pre-seed config.yaml with a watchdog block.
        let cfg = config::PateleConfig {
            watchdog: Some(watchdog::WatchdogConfig {
                notify_on_cycle_count: 7,
                ..Default::default()
            }),
            ..Default::default()
        };
        config::save(&p.root, &cfg).unwrap();
        // Also drop a stale watchdog.yaml.
        let watchdog_path = p.root.join(watchdog::WATCHDOG_CONFIG_FILENAME);
        std::fs::write(&watchdog_path, "notify_on_cycle_count: 99\n").unwrap();

        let report = migrate_v041_to_v042(&p).unwrap();
        assert!(!report.watchdog_folded);
        // Old file stays — migration doesn't overwrite user choice.
        assert!(watchdog_path.is_file());
        let cfg_after = config::load(&p.root).unwrap();
        assert_eq!(cfg_after.watchdog.unwrap().notify_on_cycle_count, 7);
    }

    #[test]
    fn migrate_reports_skipped_for_corrupt_state_json() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        std::fs::create_dir_all(p.project_patele_dir("corrupt")).unwrap();
        std::fs::write(p.project_state("corrupt"), "{not json").unwrap();

        let report = migrate_v041_to_v042(&p).unwrap();
        assert!(report.registered_slugs.is_empty());
        assert_eq!(report.skipped_paths.len(), 1);
    }

    #[test]
    fn migrate_empty_home_is_a_clean_noop() {
        let tmp = TempDir::new().unwrap();
        let p = paths(&tmp);
        let report = migrate_v041_to_v042(&p).unwrap();
        assert!(report.registered_slugs.is_empty());
        assert!(!report.watchdog_folded);
        // No config.yaml should have been written (nothing to write).
        assert!(!config::config_path(&p.root).exists());
    }
}
