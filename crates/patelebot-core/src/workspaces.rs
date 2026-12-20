//! Per-user workspace directories.
//!
//! Layout:
//!
//! ```text
//! <PATELE_WORKSPACE_DIR>/          # default: ~/.patelebot/workspace
//!   <username>/
//!     default/                     # created with every new user
//!     <workspace-name>/            # one folder per workspace created by the user
//! ```
//!
//! Regular users may only create a single folder level under their own
//! username directory. Local administrators may instead enter an absolute
//! system directory (starting with `/`).

use std::path::{Component, PathBuf};

use anyhow::{Context, Result};

use crate::paths::PatelebotPaths;
use crate::projects::{create_project, local_project_at, NewProject};

/// Folder name of every user's pre-created default workspace.
pub const DEFAULT_WORKSPACE_NAME: &str = "default";
/// Reserved username: it would collide with the default workspace leaf.
pub const RESERVED_USERNAME: &str = "default";

/// Validate a NEW account username: 1–32 ASCII letters/digits, starting with a
/// letter, and never the reserved `default` (case-insensitive).
pub fn validate_username(username: &str) -> std::result::Result<(), String> {
    if username.is_empty() || username.chars().count() > 32 {
        return Err("username must be 1-32 characters".to_string());
    }
    let mut chars = username.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() {
        return Err("username must start with an ASCII letter".to_string());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric()) {
        return Err("username may contain only ASCII letters and digits".to_string());
    }
    if username.eq_ignore_ascii_case(RESERVED_USERNAME) {
        return Err("username `default` is reserved".to_string());
    }
    Ok(())
}

/// Validate a single workspace folder name created by a regular user.
/// It must be exactly ONE path component (no separators, no `.`/`..`).
pub fn validate_workspace_name(name: &str) -> std::result::Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("workspace name must be non-empty".to_string());
    }
    if trimmed.len() > 128 {
        return Err("workspace name is too long".to_string());
    }
    if trimmed.contains('\0') || trimmed.contains('/') || trimmed.contains('\\') {
        return Err(
            "workspace name must be a single folder name without path separators".to_string(),
        );
    }
    if trimmed == "." || trimmed == ".." {
        return Err("workspace name must be a normal folder name".to_string());
    }
    let mut components = std::path::Path::new(trimmed).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(trimmed.to_string()),
        _ => Err("workspace name must be a single folder name".to_string()),
    }
}

/// The root directory owned by one user: `<workspace_root>/<username>`.
pub fn user_workspace_dir(paths: &PatelebotPaths, username: &str) -> PathBuf {
    paths.workspace_root().join(username)
}

/// The default workspace directory: `<workspace_root>/<username>/default`.
pub fn default_workspace_dir(paths: &PatelebotPaths, username: &str) -> PathBuf {
    user_workspace_dir(paths, username).join(DEFAULT_WORKSPACE_NAME)
}

/// Ensure a user's default workspace directory exists.
pub fn ensure_user_workspace(paths: &PatelebotPaths, username: &str) -> Result<PathBuf> {
    validate_username(username).map_err(|e| anyhow::anyhow!(e))?;
    let dir = default_workspace_dir(paths, username);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// Resolve the on-disk directory for a workspace creation request.
///
/// - A regular user supplies one folder name; it lands under their own
///   `<workspace_root>/<username>/` directory.
/// - The local admin may supply an absolute system directory starting with `/`
///   (filesystem root `/` itself is refused); a plain folder name is still
///   placed under the admin's own workspace directory.
pub fn resolve_workspace_dir(
    paths: &PatelebotPaths,
    username: &str,
    raw: &str,
    is_admin: bool,
) -> std::result::Result<PathBuf, String> {
    let trimmed = raw.trim();
    if is_admin && trimmed.starts_with('/') {
        if trimmed == "/" {
            return Err("workspace path must not be the filesystem root `/`".to_string());
        }
        return Ok(PathBuf::from(trimmed));
    }
    let name = validate_workspace_name(trimmed)?;
    Ok(user_workspace_dir(paths, username).join(name))
}

/// Create and register the default workspace project for a newly-created user.
///
/// The workspace folder is always `<workspace_root>/<username>/default`; the
/// project slug is `<lowercase-username>-default` (with a numeric suffix only
/// if that catalog slug is already taken). Returns `(slug, directory)`.
pub fn create_default_workspace(
    paths: &PatelebotPaths,
    username: &str,
    owner: Option<&str>,
) -> Result<(String, PathBuf)> {
    let dir = ensure_user_workspace(paths, username)?;
    if let Some(existing) = local_project_at(&paths.root, &dir)? {
        return Ok((existing.slug, existing.path));
    }
    let base = format!(
        "{}-{}",
        username.to_ascii_lowercase(),
        DEFAULT_WORKSPACE_NAME
    );
    let slug = crate::config::pick_unused_project_slug(&paths.root, &base)?;
    create_project(
        paths,
        &NewProject {
            slug: &slug,
            dir: &dir,
            team: Some("dev"),
            owner,
        },
    )?;
    Ok((slug, dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_paths(tmp: &TempDir) -> PatelebotPaths {
        PatelebotPaths {
            root: tmp.path().join(".patelebot"),
            projects_root: tmp.path().join("projects"),
        }
    }

    #[test]
    fn username_validation_is_letters_then_alphanumeric_and_not_default() {
        for ok in ["alice", "Bob2", "a", "A123b"] {
            assert!(validate_username(ok).is_ok(), "{ok} should be valid");
        }
        for bad in [
            "",
            "1alice",
            "_alice",
            "alice_bob",
            "alice-bob",
            "alice.bob",
            "ali ce",
            "default",
            "Default",
            "DEFAULT",
            "默认",
        ] {
            assert!(validate_username(bad).is_err(), "{bad:?} should be invalid");
        }
        assert!(validate_username(&"a".repeat(33)).is_err());
    }

    #[test]
    fn workspace_name_must_be_one_normal_component() {
        for ok in ["my-app", "工作区", "a_b", "v1.2"] {
            assert!(
                validate_workspace_name(ok).is_ok(),
                "{ok:?} should be valid"
            );
        }
        for bad in ["", " ", ".", "..", "../x", "a/b", "/etc", "a\\b", "a\0b"] {
            assert!(
                validate_workspace_name(bad).is_err(),
                "{bad:?} should be invalid"
            );
        }
    }

    #[test]
    fn regular_user_workspaces_live_under_their_username() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let dir = resolve_workspace_dir(&paths, "alice", "my-app", false).unwrap();
        assert_eq!(
            dir,
            paths.root.join("workspace").join("alice").join("my-app")
        );
        assert!(resolve_workspace_dir(&paths, "alice", "/etc/passwd", false).is_err());
        assert!(resolve_workspace_dir(&paths, "alice", "../bob/x", false).is_err());
        assert!(resolve_workspace_dir(&paths, "alice", "~/x", false).is_err());
    }

    #[test]
    fn admin_can_use_absolute_system_dir_but_not_relative_or_root() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let abs = resolve_workspace_dir(&paths, "patele", "/srv/app", true).unwrap();
        assert_eq!(abs, PathBuf::from("/srv/app"));
        assert!(resolve_workspace_dir(&paths, "patele", "/", true).is_err());
        assert!(resolve_workspace_dir(&paths, "patele", "~/app", true).is_err());
        assert!(resolve_workspace_dir(&paths, "patele", "rel/app", true).is_err());
        let named = resolve_workspace_dir(&paths, "patele", "my-app", true).unwrap();
        assert_eq!(
            named,
            paths.root.join("workspace").join("patele").join("my-app")
        );
    }

    #[test]
    fn ensure_user_workspace_creates_default_folder() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let dir = ensure_user_workspace(&paths, "alice").unwrap();
        assert_eq!(dir, paths.root.join("workspace/alice/default"));
        assert!(dir.is_dir());
    }

    #[test]
    fn default_workspace_is_registered_for_owner() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let (slug, dir) = create_default_workspace(&paths, "Alice", Some("user:u1")).unwrap();
        assert_eq!(slug, "alice-default");
        assert_eq!(dir, paths.root.join("workspace/Alice/default"));
        assert!(dir.join(".patelebot/state.json").is_file());
        let entry = crate::config::lookup_project(&paths.root, &slug)
            .unwrap()
            .unwrap();
        assert_eq!(entry.path, dir);
    }
}
