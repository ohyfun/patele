//! Embedded Pi extension bridge and interaction contract.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::{patele_root_from_env, HarnessError};

pub const BRIDGE_STATUS_KEY: &str = "patele.bridge";

/// Every patele MCP tool a managed session may be served. The bridge itself
/// contains no copy of this list: it registers and reports what `tools/list`
/// actually returned. This adapter-side set turns an UNKNOWN name into a spawn
/// failure, and the web `/mcp` integration test locks it to the server's full
/// face.
///
/// It is a KNOWN set, not a required one: the daemon composes the face per
/// caller, so a depth-capped or `tools:"read"` child legitimately sees a subset
/// (and a `tools:"none"` child sees nothing at all). Demanding the full list
/// would make exactly the sessions the face exists to slim down fail to start.
pub const KNOWN_MCP_TOOL_NAMES: &[&str] = &[
    "status",
    "pi_agent_status",
    "chat_send_file",
    "agent",
    "agent_read",
    "agent_stop",
];

const BRIDGE_SOURCE: &str = include_str!("patele_bridge.mjs");

pub fn bridge_source() -> &'static str {
    BRIDGE_SOURCE
}

pub fn materialize_bridge() -> Result<PathBuf, HarnessError> {
    let root = patele_root_from_env()
        .ok_or_else(|| HarnessError::SpawnFailed("cannot resolve PATELE_HOME".into()))?;
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()?.join(root)
    };
    let runtime_dir = root.join("runtime").join("pi");
    // Per-process cache: every cold spawn/resume used to read + compare +
    // chmod the bridge file again. The file is content-addressed by hash, so
    // an existing path only needs a cheap `is_file` check.
    if let Ok(cache) = bridge_cache().lock() {
        if let Some(path) = cache.get(&root) {
            if path.is_file() {
                return Ok(path.clone());
            }
        }
    }
    std::fs::create_dir_all(&runtime_dir)?;
    let hash = bridge_hash();
    let path = runtime_dir.join(format!("patele-bridge-{hash}.mjs"));
    if path.exists() {
        let existing = std::fs::read(&path)?;
        if existing != BRIDGE_SOURCE.as_bytes() {
            return Err(HarnessError::Io(format!(
                "Pi bridge hash collision at {}",
                path.display()
            )));
        }
        set_private_permissions(&path)?;
        remember_bridge(&root, &path);
        return Ok(path);
    }

    // Unique per materialization: `materialize_bridge` is sync and can run on
    // concurrent tokio workers; a pid-only temp name made the loser fail the
    // whole session spawn with AlreadyExists.
    static BRIDGE_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let tmp = runtime_dir.join(format!(
        ".patele-bridge-{hash}-{}-{}.tmp",
        std::process::id(),
        BRIDGE_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(BRIDGE_SOURCE.as_bytes())?;
    file.sync_all()?;
    drop(file);
    match std::fs::rename(&tmp, &path) {
        Ok(()) => {}
        Err(error) if path.exists() => {
            let _ = std::fs::remove_file(&tmp);
            if std::fs::read(&path)? != BRIDGE_SOURCE.as_bytes() {
                return Err(HarnessError::Io(format!(
                    "Pi bridge materialization raced with different content: {error}"
                )));
            }
        }
        Err(error) => return Err(error.into()),
    }
    set_private_permissions(&path)?;
    if let Ok(dir) = std::fs::File::open(&runtime_dir) {
        let _ = dir.sync_all();
    }
    remember_bridge(&root, &path);
    Ok(path)
}

fn bridge_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| format!("{:x}", Sha256::digest(BRIDGE_SOURCE.as_bytes())))
}

fn bridge_cache() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remember_bridge(root: &std::path::Path, path: &std::path::Path) {
    if let Ok(mut cache) = bridge_cache().lock() {
        if cache.len() >= 64 && !cache.contains_key(root) {
            cache.clear();
        }
        cache.insert(root.to_path_buf(), path.to_path_buf());
    }
}

fn set_private_permissions(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Gate the names the bridge reported at `session_start`: no duplicates, and
/// every name must be one patele actually ships. A SUBSET is valid (the daemon
/// serves a per-caller face) and so is the EMPTY set (`agent{tools:"none"}`).
pub fn validate_ready_names(names: &[String]) -> Result<(), String> {
    let actual: HashSet<&str> = names.iter().map(String::as_str).collect();
    if actual.len() != names.len() {
        return Err("Pi bridge reported duplicate tool names".to_string());
    }
    let known: HashSet<String> = KNOWN_MCP_TOOL_NAMES
        .iter()
        .map(|name| format!("patele_{name}"))
        .collect();
    let mut unknown: Vec<&str> = actual
        .iter()
        .filter(|name| !known.contains(**name))
        .copied()
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        let mut known: Vec<_> = known.into_iter().collect();
        known.sort();
        return Err(format!(
            "Pi bridge reported unknown patele tools [{}]; known: [{}]",
            unknown.join(", "),
            known.join(", ")
        ));
    }
    Ok(())
}

pub fn parse_ready_status(
    status_key: &str,
    status_text: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    if status_key != BRIDGE_STATUS_KEY {
        return Ok(None);
    }
    let text =
        status_text.ok_or_else(|| "Pi bridge cleared status before becoming ready".to_string())?;
    let names = text
        .strip_prefix("ready:")
        .ok_or_else(|| format!("invalid Pi bridge status `{text}`"))?
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    validate_ready_names(&names)?;
    Ok(Some(names))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_has_no_prompt_mutation_surface() {
        for forbidden in [
            "pi.on(\"before_agent_start\"",
            "pi.on(\"context\"",
            "systemPrompt",
            "promptGuidelines",
            "promptSnippet",
        ] {
            assert!(!bridge_source().contains(forbidden), "found {forbidden}");
        }
        for name in KNOWN_MCP_TOOL_NAMES {
            assert!(
                !bridge_source().contains(&format!("\"{name}\"")),
                "bridge must discover `{name}` from tools/list"
            );
        }
        assert!(!bridge_source().contains("\"properties\""));
    }

    #[test]
    fn ready_gate_accepts_any_subset_of_the_known_face_and_rejects_strangers() {
        let names = KNOWN_MCP_TOOL_NAMES
            .iter()
            .map(|name| format!("patele_{name}"))
            .collect::<Vec<_>>();
        validate_ready_names(&names).unwrap();
        // A per-caller face is a SUBSET — a depth-capped child gets one tool,
        // and a `tools:"none"` child gets none. Both are ready.
        validate_ready_names(&names[..1]).unwrap();
        validate_ready_names(&[]).unwrap();
        // A name patele does not ship is a wiring bug, not a slim face.
        assert!(validate_ready_names(&["patele_session_spawn".to_string()]).is_err());
        // Duplicates still fail.
        assert!(validate_ready_names(&[names[0].clone(), names[0].clone()]).is_err());
    }
}
