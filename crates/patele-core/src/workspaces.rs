//! Per-user workspace directories.
//!
//! Layout:
//!
//! ```text
//! <PATELE_WORKSPACE_DIR>/          # default: ~/.patele/workspace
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

use crate::paths::PatelePaths;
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
pub fn user_workspace_dir(paths: &PatelePaths, username: &str) -> PathBuf {
    paths.workspace_root().join(username)
}

/// The default workspace directory: `<workspace_root>/<username>/default`.
pub fn default_workspace_dir(paths: &PatelePaths, username: &str) -> PathBuf {
    user_workspace_dir(paths, username).join(DEFAULT_WORKSPACE_NAME)
}

/// Whether `candidate` resolves (canonicalized, following symlinks) inside
/// `root`. Both paths must exist for containment to be provable.
pub fn path_within_dir(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let (Ok(root), Ok(candidate)) = (root.canonicalize(), candidate.canonicalize()) else {
        return false;
    };
    candidate.starts_with(root)
}

/// Whether `dir` is inside `<workspace_root>/<username>/` after resolving
/// symlinks and `..` components. Enforced for every non-admin workspace
/// access.
pub fn is_within_user_workspace(
    paths: &PatelePaths,
    username: &str,
    dir: &std::path::Path,
) -> bool {
    path_within_dir(&user_workspace_dir(paths, username), dir)
}

/// Mark the workspace rooted at `dir` as an admin-added external workspace
/// (or clear the flag). Persists the metadata into the workspace's
/// `.patele/state.json` so it survives restarts.
pub fn set_external_workspace_metadata(dir: &std::path::Path, external: bool) -> Result<()> {
    let state_path = PatelePaths::project_state_in(dir);
    let mut state = crate::state::ProjectState::load(&state_path)
        .with_context(|| format!("load {}", state_path.display()))?;
    if state.workspace_external != external {
        state.workspace_external = external;
        state.save(&state_path)?;
    }
    Ok(())
}

/// Ensure a user's default workspace directory exists.
pub fn ensure_user_workspace(paths: &PatelePaths, username: &str) -> Result<PathBuf> {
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
    paths: &PatelePaths,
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
/// project slug is `default` (with a numeric suffix only if that catalog slug
/// is already taken). Returns `(slug, directory)`.
///
/// The catalogue slug is picked and then registered as two steps, so a
/// concurrent create can take the same slug in between; the registry then
/// refuses with `ProjectSlugTaken` and we re-pick instead of overwriting the
/// other project's entry.
pub fn create_default_workspace(
    paths: &PatelePaths,
    username: &str,
    owner: Option<&str>,
) -> Result<(String, PathBuf)> {
    let dir = ensure_user_workspace(paths, username)?;
    if let Some(existing) = local_project_at(&paths.root, &dir)? {
        return Ok((existing.slug, existing.path));
    }
    // The default workspace's name is simply `default` (never prefixed with
    // the username). Reuse the catalog's collision helper only as a fallback.
    for _ in 0..8 {
        let slug = crate::config::pick_unused_project_slug(&paths.root, DEFAULT_WORKSPACE_NAME)?;
        match create_project(
            paths,
            &NewProject {
                slug: &slug,
                dir: &dir,
                team: Some("dev"),
                owner,
            },
        ) {
            Ok(_) => return Ok((slug, dir)),
            Err(err)
                if err
                    .downcast_ref::<crate::projects::ProjectSlugTaken>()
                    .is_some() =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    anyhow::bail!("could not allocate a default-workspace slug for {username} after 8 attempts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_paths(tmp: &TempDir) -> PatelePaths {
        PatelePaths {
            root: tmp.path().join(".patele"),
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
    fn workspace_containment_rejects_escapes_and_symlinks() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let alice_root = user_workspace_dir(&paths, "alice");
        let bob_root = user_workspace_dir(&paths, "bob");
        let alice_ws = alice_root.join("demo");
        let bob_ws = bob_root.join("demo");
        std::fs::create_dir_all(&alice_ws).unwrap();
        std::fs::create_dir_all(&bob_ws).unwrap();
        assert!(is_within_user_workspace(&paths, "alice", &alice_ws));
        assert!(!is_within_user_workspace(&paths, "alice", &bob_ws));
        assert!(!is_within_user_workspace(
            &paths,
            "alice",
            &bob_ws.join("..").join("..").join("bob").join("demo")
        ));
        // A symlink inside alice's directory pointing at bob's directory must
        // not count as alice's workspace.
        #[cfg(unix)]
        {
            let link = alice_root.join("escape");
            std::os::unix::fs::symlink(&bob_ws, &link).unwrap();
            assert!(!is_within_user_workspace(&paths, "alice", &link));
        }
    }

    #[test]
    fn external_workspace_metadata_is_persisted_in_state_json() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let dir = tmp.path().join("external-dir");
        create_project(
            &paths,
            &NewProject {
                slug: "external",
                dir: &dir,
                team: Some("dev"),
                owner: Some("user:web-api"),
            },
        )
        .unwrap();
        set_external_workspace_metadata(&dir, true).unwrap();
        let state = crate::state::ProjectState::load(&PatelePaths::project_state_in(&dir)).unwrap();
        assert!(state.workspace_external);
        assert_eq!(state.owner.as_deref(), Some("user:web-api"));
        // Survives a fresh load from disk.
        let raw = std::fs::read_to_string(PatelePaths::project_state_in(&dir)).unwrap();
        assert!(raw.contains("\"workspace_external\": true"), "{raw}");
    }

    #[test]
    fn default_workspace_is_registered_for_owner() {
        let tmp = TempDir::new().unwrap();
        let paths = test_paths(&tmp);
        let (slug, dir) = create_default_workspace(&paths, "Alice", Some("user:u1")).unwrap();
        assert_eq!(slug, "default");
        assert_eq!(dir, paths.root.join("workspace/Alice/default"));
        assert!(dir.join(".patele/state.json").is_file());
        let entry = crate::config::lookup_project(&paths.root, &slug)
            .unwrap()
            .unwrap();
        assert_eq!(entry.path, dir);
    }
}
