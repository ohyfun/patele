//! Read-side helper for project-scoped agent definitions
//! (`.claude/agents/<role>.md`), used by the session runtime when a session
//! carries a role name.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// `<project_dir>/.claude/agents/` — the directory holding `<role>.md`
/// subagent definition files.
pub fn agents_dir(project_dir: &Path) -> std::path::PathBuf {
    project_dir.join(".claude").join("agents")
}

/// Full single-role payload. `frontmatter` is a free-form JSON object (empty
/// object when the file has no frontmatter fence); `body` is the markdown
/// after the closing fence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoleDetail {
    pub role: String,
    pub frontmatter: serde_json::Value,
    pub body: String,
}

/// Mirror of `admin_actions::validate_bot_name` (the write/PUT path
/// validator) — kept independent here so the read-side resource API
/// doesn't reach across modules for a few lines, and so a malicious
/// `{role}` path param can never escape `.claude/agents/`. A `role`
/// containing `/`, `\`, `..`, a leading `.`, or that is empty is
/// rejected; only `[a-z0-9_-]` is allowed, which subsumes all of those
/// (axum percent-decodes the path param before it reaches us, so a
/// `..%2f..%2f` traversal arrives as literal `../../` and is caught by
/// the `/` / `.` rejection). Read and write **must** agree on the
/// accepted character set.
fn validate_role_name(role: &str) -> Result<()> {
    if role.is_empty() {
        anyhow::bail!("role name must be non-empty");
    }
    for ch in role.chars() {
        let ok = ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-';
        if !ok {
            anyhow::bail!("role name `{role}`: character `{ch}` not allowed (only [a-z0-9_-])");
        }
    }
    Ok(())
}

/// Read a single role file. Returns `Ok(None)` when the file does not
/// exist (the caller maps that to 404); `Err` only on a genuine read
/// failure (which now includes an invalid / path-traversing `role` —
/// the web handler maps that to 400, not 404). Frontmatter parse
/// failures fold to an empty object rather than erroring.
pub fn read_role(project_dir: &Path, role: &str) -> Result<Option<RoleDetail>> {
    validate_role_name(role)?;
    let path = agents_dir(project_dir).join(format!("{role}.md"));
    if !path.exists() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(&path).with_context(|| format!("read role {}", path.display()))?;
    let (frontmatter, body) = split_frontmatter(&text);
    Ok(Some(RoleDetail {
        role: role.to_string(),
        frontmatter,
        body,
    }))
}

/// Split a subagent `.md` into `(frontmatter_json, body)`. No fence →
/// empty object + the full text as body. Accepts a leading BOM and
/// CRLF line endings (Windows-authored files). A frontmatter block that
/// fails to parse as YAML folds to an empty object (the body still
/// returns intact) so a typo in one file never poisons the read.
fn split_frontmatter(text: &str) -> (serde_json::Value, String) {
    let empty = || serde_json::Value::Object(serde_json::Map::new());
    let normalised = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let after_open = if let Some(rest) = normalised.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = normalised.strip_prefix("---") {
        match rest.strip_prefix('\n') {
            Some(r) => r,
            None => return (empty(), normalised),
        }
    } else {
        return (empty(), normalised);
    };
    let Some(close_idx) = find_closing_fence(after_open) else {
        return (empty(), normalised);
    };
    let frontmatter_text = &after_open[..close_idx];
    let mut body = &after_open[close_idx + 3..];
    if let Some(rest) = body.strip_prefix('\n') {
        body = rest;
    }
    let frontmatter = match serde_yaml::from_str::<serde_json::Value>(frontmatter_text) {
        Ok(v) if v.is_null() => empty(),
        Ok(v) => v,
        Err(_) => empty(),
    };
    (frontmatter, body.to_string())
}

fn find_closing_fence(s: &str) -> Option<usize> {
    let mut idx = 0;
    for line in s.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\n', '\r']);
        if trimmed == "---" {
            return Some(idx);
        }
        idx += line.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn seed(dir: &Path, role: &str, body: &str) {
        let agents = agents_dir(dir);
        fs::create_dir_all(&agents).unwrap();
        fs::write(agents.join(format!("{role}.md")), body).unwrap();
    }

    #[test]
    fn read_role_missing_returns_none() {
        let tmp = TempDir::new().unwrap();
        assert!(read_role(tmp.path(), "ghost").unwrap().is_none());
    }

    #[test]
    fn read_role_rejects_path_traversal() {
        let tmp = TempDir::new().unwrap();
        seed(tmp.path(), "cto", "---\nmodel: opus\n---\nlead body\n");
        for evil in [
            "../secret",
            "../../etc/passwd",
            "/etc/passwd",
            ".hidden",
            "",
            "a/b",
        ] {
            assert!(read_role(tmp.path(), evil).is_err(), "{evil}");
        }
        let detail = read_role(tmp.path(), "cto").unwrap().unwrap();
        assert_eq!(detail.frontmatter.get("model").unwrap(), "opus");
    }

    #[test]
    fn read_role_returns_frontmatter_and_body() {
        let tmp = TempDir::new().unwrap();
        seed(
            tmp.path(),
            "reviewer",
            "---\nname: reviewer\nmodel: sonnet\n---\nBody.\n",
        );
        let detail = read_role(tmp.path(), "reviewer").unwrap().unwrap();
        assert_eq!(detail.role, "reviewer");
        assert_eq!(detail.frontmatter.get("model").unwrap(), "sonnet");
        assert_eq!(detail.body, "Body.\n");
    }
}
