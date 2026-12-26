//! Project-local and user-level skill readers.
//!
//! Project skills live under `<project>/.agents/skills/<skill>/SKILL.md` (with
//! the legacy `.claude/skills` face as a fallback); the user-level library
//! lives under `~/.patele/skills/` and supports nested ids.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// One entry in the project skill list (`GET .../skills`) — a leaf directory
/// under the selected project-local skill face. `description` is pulled from
/// the SKILL.md frontmatter when present ("" otherwise) so the web composer's
/// skill picker can show what each skill does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    /// Directory name (`deep-research` for `.claude/skills/deep-research/`).
    pub skill: String,
    /// Frontmatter `description`, or "" when absent.
    pub description: String,
}

/// One entry in the global user-level skill library. Unlike project-local
/// [`SkillSummary`], `id` may be a nested POSIX path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibrarySkillSummary {
    /// Directory path relative to the library root, using `/` separators.
    pub id: String,
    /// Frontmatter `description`, or "" when absent.
    pub description: String,
    /// Absolute path to the skill's `SKILL.md` entrypoint.
    pub path: PathBuf,
}

/// List the project's local skills, sorted by leaf id.
///
/// The neutral `<project>/.agents/skills` face wins whenever it exists and is
/// followed when it is a directory symlink. Only when that face is absent do
/// we inspect the legacy `<project>/.claude/skills`, and a symlink is never
/// accepted as the legacy entity. Missing faces yield an empty vec; an
/// unreadable SKILL.md is skipped, never fatal.
pub fn list_skills(project_dir: &Path) -> Result<Vec<SkillSummary>> {
    let neutral = project_dir.join(".agents").join("skills");
    let dir = if neutral.exists() {
        neutral
    } else {
        let legacy = project_dir.join(".claude").join("skills");
        match fs::symlink_metadata(&legacy) {
            Ok(metadata) if metadata.file_type().is_dir() => legacy,
            _ => return Ok(Vec::new()),
        }
    };
    let rd = fs::read_dir(&dir).with_context(|| format!("read_dir {}", dir.display()))?;
    let mut out: Vec<SkillSummary> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(skill) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let md = path.join("SKILL.md");
        let text = match fs::read_to_string(&md) {
            Ok(s) => s,
            Err(_) => continue, // no SKILL.md → not a skill dir
        };
        let (frontmatter, _body) = split_frontmatter(&text);
        out.push(SkillSummary {
            skill: skill.to_string(),
            description: scalar_field(&frontmatter, "description"),
        });
    }
    out.sort_by(|a, b| a.skill.cmp(&b.skill));
    Ok(out)
}

/// Recursively list every valid `<root>/<id>/SKILL.md` in a global skill
/// library. Hidden or invalid path components are not traversed, unreadable
/// entries are skipped, and results are sorted deterministically by id.
pub fn list_library_skills(root: &Path) -> Vec<LibrarySkillSummary> {
    let Ok(root) = fs::canonicalize(root) else {
        return Vec::new();
    };
    if !root.is_dir() {
        return Vec::new();
    }
    let mut out = Vec::new();
    scan_library_dir(&root, &root, &mut out);
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Resolve `PATELE_HOME` and list its canonical [`crate::PatelePaths::skills_dir`].
pub fn list_default_library_skills() -> Result<Vec<LibrarySkillSummary>> {
    let paths = crate::PatelePaths::from_env()?;
    Ok(list_default_library_skills_in(&paths.root))
}

/// List the canonical global skill library under an explicitly supplied
/// patele home. This is the hermetic seam for callers/tests that already own
/// a [`crate::PatelePaths`] root and must not re-resolve process environment.
pub fn list_default_library_skills_in(patele_root: &Path) -> Vec<LibrarySkillSummary> {
    list_library_skills(&patele_root.join("skills"))
}

fn scan_library_dir(root: &Path, dir: &Path, out: &mut Vec<LibrarySkillSummary>) {
    if dir != root {
        let md = dir.join("SKILL.md");
        if md.is_file() {
            if let Some(id) = library_id(root, dir) {
                match fs::read_to_string(&md) {
                    Ok(text) => {
                        let (frontmatter, _body) = split_frontmatter(&text);
                        out.push(LibrarySkillSummary {
                            id,
                            description: scalar_field(&frontmatter, "description"),
                            path: md,
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, path = %md.display(), "library SKILL.md read failed; skipping");
                    }
                }
            }
        }
    }

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(error = %err, path = %dir.display(), "skill library directory read failed; skipping");
            return;
        }
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(segment) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if segment.starts_with('.') || crate::validate_skill_library_id(&segment).is_err() {
            continue;
        }
        scan_library_dir(root, &entry.path(), out);
    }
}

fn library_id(root: &Path, dir: &Path) -> Option<String> {
    let relative = dir.strip_prefix(root).ok()?;
    let mut segments = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(segment) = component else {
            return None;
        };
        let segment = segment.to_str()?;
        if segment.starts_with('.') {
            return None;
        }
        segments.push(segment);
    }
    let id = segments.join("/");
    crate::validate_skill_library_id(&id).ok()?;
    Some(id)
}

/// Split a subagent `.md` into `(frontmatter_json, body)`. No fence →
/// empty object + the full text as body. Accepts a leading BOM and
/// CRLF line endings (Windows-authored files). A frontmatter block that
/// fails to parse as YAML folds to an empty object (the body still
/// returns intact) so a typo in one file never poisons the list.
///
/// This mirrors `patele-web::teams::subagent_resolver::parse_definition`
/// — kept independent here so the read-side resource API doesn't reach
/// across crates for a 30-line parser.
fn split_frontmatter(text: &str) -> (serde_json::Value, String) {
    let empty = || serde_json::Value::Object(serde_json::Map::new());
    let normalised = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    // Opening fence must be `---` at the very start (optionally `---\n`).
    let after_open = if let Some(rest) = normalised.strip_prefix("---\n") {
        rest
    } else if let Some(rest) = normalised.strip_prefix("---") {
        // `---` with no trailing newline (e.g. EOF or `--- name: x`): only
        // treat it as a fence when the very next char is a newline.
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
    let mut body = &after_open[close_idx + 3..]; // skip the closing `---`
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

/// Find the closing `---` fence (a line that is exactly `---`), scanning
/// line-by-line so a `---` inside a YAML block scalar isn't mistaken for
/// the fence. Returns the byte offset of the fence within `s`.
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

/// Pull a string scalar from the frontmatter, returning "" when the key
/// is absent or not a string.
fn scalar_field(fm: &serde_json::Value, key: &str) -> String {
    fm.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_frontmatter_handles_bom_and_crlf() {
        let text = "\u{feff}---\r\nmodel: opus\r\n---\r\nbody\r\n";
        let (fm, body) = split_frontmatter(text);
        assert_eq!(fm.get("model").unwrap(), "opus");
        assert_eq!(body, "body\n");
    }

    #[test]
    fn list_skills_reads_skill_md_descriptions_sorted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let skills = tmp.path().join(".claude").join("skills");
        std::fs::create_dir_all(skills.join("zeta")).unwrap();
        std::fs::write(
            skills.join("zeta").join("SKILL.md"),
            "---\ndescription: z skill\n---\nbody\n",
        )
        .unwrap();
        std::fs::create_dir_all(skills.join("alpha")).unwrap();
        std::fs::write(skills.join("alpha").join("SKILL.md"), "no frontmatter\n").unwrap();
        // A dir WITHOUT SKILL.md is not a skill; a stray file is ignored.
        std::fs::create_dir_all(skills.join("not-a-skill")).unwrap();
        std::fs::write(skills.join("README.md"), "stray\n").unwrap();

        let out = list_skills(tmp.path()).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].skill, "alpha");
        assert_eq!(out[0].description, "");
        assert_eq!(out[1].skill, "zeta");
        assert_eq!(out[1].description, "z skill");
    }

    #[test]
    fn list_skills_prefers_agents_face_over_legacy_entity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let neutral = tmp.path().join(".agents/skills/neutral");
        let legacy = tmp.path().join(".claude/skills/legacy");
        std::fs::create_dir_all(&neutral).unwrap();
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            neutral.join("SKILL.md"),
            "---\ndescription: neutral face\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            legacy.join("SKILL.md"),
            "---\ndescription: legacy face\n---\nbody\n",
        )
        .unwrap();

        let out = list_skills(tmp.path()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].skill, "neutral");
        assert_eq!(out[0].description, "neutral face");
    }

    #[cfg(unix)]
    #[test]
    fn list_skills_does_not_treat_symlinked_claude_face_as_legacy_entity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("legacy-target/linked");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), "---\ndescription: linked\n---\n").unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("legacy-target"),
            tmp.path().join(".claude/skills"),
        )
        .unwrap();

        assert!(list_skills(tmp.path()).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn list_skills_follows_agents_face_directory_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("skill-entities/linked");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), "---\ndescription: linked\n---\n").unwrap();
        std::fs::create_dir_all(tmp.path().join(".agents")).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("skill-entities"),
            tmp.path().join(".agents/skills"),
        )
        .unwrap();

        let out = list_skills(tmp.path()).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].skill, "linked");
    }

    #[test]
    fn list_library_skills_is_recursive_hidden_safe_and_sorted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let patele_root = tmp.path().join("home");
        let root = patele_root.join("skills");
        for dir in [
            "zeta",
            "baoyu-skills/baoyu-comic",
            ".git/hidden",
            "owner/.hidden",
            "Upper/hidden",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("zeta/SKILL.md"),
            "---\ndescription: z skill\n---\nbody\n",
        )
        .unwrap();
        std::fs::write(
            root.join("baoyu-skills/baoyu-comic/SKILL.md"),
            "---\ndescription: nested skill\n---\nbody\n",
        )
        .unwrap();
        for hidden in [
            ".git/hidden/SKILL.md",
            "owner/.hidden/SKILL.md",
            "Upper/hidden/SKILL.md",
        ] {
            std::fs::write(root.join(hidden), "---\ndescription: hidden\n---\n").unwrap();
        }
        std::fs::write(root.join(".sources.json"), "{}\n").unwrap();
        let decoy = tmp.path().join("decoy/skills/host-only");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::write(
            decoy.join("SKILL.md"),
            "---\ndescription: must stay outside injected root\n---\n",
        )
        .unwrap();

        let out = list_default_library_skills_in(&patele_root);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, "baoyu-skills/baoyu-comic");
        assert_eq!(out[0].description, "nested skill");
        assert_eq!(out[0].path, root.join("baoyu-skills/baoyu-comic/SKILL.md"));
        assert!(out[0].path.is_absolute());
        assert_eq!(out[1].id, "zeta");
        assert_eq!(out[1].description, "z skill");
    }

    #[test]
    fn list_skills_empty_without_skills_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(list_skills(tmp.path()).unwrap().is_empty());
    }
}
