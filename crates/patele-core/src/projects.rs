//! Project creation. [`create_project`] is the one path every entry (`patele
//! init`, web `POST /projects`, IM `/newproject`, the satellite project binding)
//! goes through; the rest are slug and path helpers around it. Pure: no tmux
//! side effects, just file creation in the project working tree.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context, Result};

use crate::paths::PatelePaths;
use crate::state::ProjectState;

/// Slugify a free-text project request: keep `[a-z0-9]`, collapse other
/// runs to `-`, trim, lower-case, and cap at 40 chars. When the cap
/// would split a word, the slug is rolled back to the previous `-` so
/// e.g. "Build a tiny Python CLI that converts CSV to JSON" stays
/// `build-a-tiny-python-cli-that-converts` rather than `...converts-cs`.
/// Empty result is replaced by `project`.
pub fn slugify(input: &str) -> String {
    const MAX: usize = 40;
    let mut out = String::with_capacity(input.len());
    let mut last_dash = false;
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        return "project".into();
    }
    if trimmed.len() <= MAX {
        return trimmed.to_string();
    }
    // Hard cap at MAX, then if we cut mid-word roll back to the
    // previous `-` so we don't ship a half-token like `converts-cs`.
    // Single tokens longer than MAX (e.g. `aaaa…`) keep the hard cut
    // since there's no boundary to fall back to.
    let head = &trimmed[..MAX];
    let trimmed_head = match head.rfind('-') {
        Some(idx) if idx > 0 => &head[..idx],
        _ => head,
    };
    trimmed_head.trim_end_matches('-').to_string()
}

/// V0.2.2 F34 Tier 4: token-aware deterministic slug generator. Used
/// when the meta-agent / `pi -p` tier is unavailable (no LLM,
/// `--no-auto-slug`, env `PATELE_AUTO_SLUG=off`). Improves over
/// `slugify()`'s 40-char char-level cap by:
///
/// 1. Reusing `slugify` for character normalization (`[a-z0-9]` +
///    `-` collapsing).
/// 2. Splitting on `-` into tokens; filtering out:
///    - English stop words (`a`/`an`/`the`/`of`/`to`/`for`/`with`/
///      `that`/`and`/`or`/`in`/`on`/`at`/`is`/`are`).
///    - Pure-digit tokens (`v2` / `2k` are kept because they contain
///      letters; `2` / `42` are dropped).
///    - Tokens shorter than 2 chars.
/// 3. De-duplicating consecutive repeats (`patele patele ui` →
///    `patele ui`).
/// 4. Taking the first 3 surviving tokens, joined by `-`.
/// 5. If everything was filtered, falling back to the raw `slugify()`
///    output so the caller never gets an empty slug.
///
/// **`slugify()` is not modified** — it still backs the meta-agent
/// `meta-<handle>` path where the handle should be normalized
/// verbatim.
pub fn slugify_brief(input: &str) -> String {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "the", "of", "to", "for", "with", "that", "and", "or", "in", "on", "at", "is",
        "are",
    ];
    const MAX_TOKENS: usize = 3;

    let normalized = slugify(input);
    if normalized == "project" {
        // The char-level path already gave up; nothing for the
        // token filter to do.
        return normalized;
    }

    let mut kept: Vec<&str> = Vec::new();
    for token in normalized.split('-') {
        if token.len() < 2 {
            continue;
        }
        if STOP_WORDS.contains(&token) {
            continue;
        }
        if token.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if kept.last().is_some_and(|prev| *prev == token) {
            continue;
        }
        kept.push(token);
        if kept.len() >= MAX_TOKENS {
            break;
        }
    }

    if kept.is_empty() {
        // Everything got filtered (e.g. brief "to of and"). Fall
        // back to the raw normalized slug so the caller still gets
        // something usable rather than `project`.
        return normalized;
    }
    kept.join("-")
}

/// Pick an unused slug under `paths.projects_root`, prefixed with the
/// project's team name so `~/.claude/rules/patele-lessons-<team>.md`
/// `paths:` frontmatter (`~/projects/<team>-*`) actually matches the
/// project directory at session start (M4 main path; F22 fix, 2026-05-06).
///
/// Tries `<team>-<base>` first, then appends an incrementing integer
/// (`<team>-<base>2`, `<team>-<base>3`, …) on collision.
///
/// V0.2.2 F34: the `base` argument is a free-text request — it gets
/// run through `slugify_brief` (token-aware) so `<team>-<base>` stays
/// readable. Callers that already have a deliberate slug (eg
/// `--slug patele-ui`) should use [`pick_unused_slug_verbatim`] which
/// skips token filtering and only enforces team prefix + collision
/// retry.
pub fn pick_unused_slug(paths: &PatelePaths, base: &str, team: &str) -> Result<String> {
    let base = slugify_brief(base);
    pick_unused_under_team_prefix(paths, &base, team)
}

/// V0.4.2 F75 reviewer fix: validate that `slug` matches the on-disk
/// slug grammar — `[a-z0-9][a-z0-9-]*`, length ≤ 60, no leading /
/// trailing dash. Returns the trimmed string on success. Use this
/// from CLI parsers (`patele init --slug`, `patele project new <slug>`) so
/// invalid input fails loud before any directory is created.
pub fn validate_slug_format(slug: &str) -> Result<String> {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("slug must be non-empty"));
    }
    if trimmed.len() > 60 {
        return Err(anyhow!(
            "slug too long ({} chars > 60); use a shorter name",
            trimmed.len()
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(anyhow!(
            "slug must match [a-z0-9-]+ (lowercase ASCII, digits, dashes only); got {trimmed:?}",
        ));
    }
    if trimmed.starts_with('-') || trimmed.ends_with('-') {
        return Err(anyhow!(
            "slug must not start or end with `-`; got {trimmed:?}",
        ));
    }
    Ok(trimmed.to_string())
}

/// V0.2.2 F34 Tier 1: pick an unused slug from a deliberate user-
/// chosen base. Skips token filtering (the user has already named
/// the project) and only does:
///
/// - Validate `[a-z0-9-]+`, length ≤ 60, no leading / trailing dash.
/// - B2 prefix semantics: if `slug` already starts with `<team>-`
///   keep it verbatim; otherwise prepend `<team>-`.
/// - Collision retry via an incrementing numeric suffix (same as
///   `pick_unused_slug`): `base`, `base2`, `base3`, …
pub fn pick_unused_slug_verbatim(paths: &PatelePaths, slug: &str, team: &str) -> Result<String> {
    let trimmed = validate_slug_format(slug)?;
    let team_prefix = format!("{team}-");
    let prefixed = if trimmed.starts_with(&team_prefix) || trimmed == team {
        trimmed.to_string()
    } else {
        format!("{team_prefix}{trimmed}")
    };
    pick_unused_with_prefixed(paths, &prefixed)
}

/// Internal helper: takes an already-prefixed slug, returns the same
/// or a numerically-accumulated retry on collision. Shared between the
/// verbatim (`--slug`) and brief-derived paths.
fn pick_unused_under_team_prefix(paths: &PatelePaths, base: &str, team: &str) -> Result<String> {
    let prefixed = format!("{team}-{base}");
    pick_unused_with_prefixed(paths, &prefixed)
}

/// Return `prefixed` if its directory is free, otherwise append an
/// incrementing integer until an unused slug is found: `prefixed`,
/// `prefixed2`, `prefixed3`, … (D2.6 — replaces the old random `-{4hex}`
/// suffix so repeated `demo` creates land on the readable `demo2` /
/// `demo3` rather than `demo-3f9a`).
fn pick_unused_with_prefixed(paths: &PatelePaths, prefixed: &str) -> Result<String> {
    if !paths.project_dir(prefixed).exists() {
        return Ok(prefixed.to_string());
    }
    // Start at 2 so the first collision yields `<base>2` (human-friendly:
    // the original is the implicit "1").
    for n in 2.. {
        let candidate = format!("{prefixed}{n}");
        if !paths.project_dir(&candidate).exists() {
            return Ok(candidate);
        }
    }
    unreachable!("integer accumulation always finds a free slug")
}

/// What a project creation is made from. See [`create_project`].
#[derive(Debug, Clone, Copy)]
pub struct NewProject<'a> {
    pub slug: &'a str,
    /// The working tree. Created when absent; files already in it are left alone.
    pub dir: &'a Path,
    /// `None` = `dev` for a fresh project, keep the recorded team on a refresh.
    pub team: Option<&'a str>,
    /// `ProjectState.owner` to stamp. `None` = leave unowned (fresh) / keep the
    /// existing owner (refresh).
    pub owner: Option<&'a str>,
}

/// What [`create_project`] did, for the callers' receipts.
#[derive(Debug, Clone)]
pub struct NewProjectReport {
    pub dir: PathBuf,
    /// `false` = `.patele/state.json` already existed and was refreshed.
    pub fresh: bool,
    /// The team now recorded in `state.json` and the registry.
    pub team: String,
    /// The owner now recorded in `state.json`.
    pub owner: Option<String>,
    /// A placeholder `AGENTS.md` was written (the project had neither
    /// `CLAUDE.md` nor `AGENTS.md`).
    pub agents_md_scaffolded: bool,
}

/// The one way a project comes into being — `patele init`, web
/// `POST /projects`, IM `/newproject` and the satellite project binding all
/// call this, so every entry leaves the same files behind:
///
/// - `<project>/.patele/state.json` (created, or refreshed when present);
/// - `<project>/AGENTS.md` — a placeholder, only when the project has neither
///   `CLAUDE.md` nor `AGENTS.md`;
/// - `.patele/` appended to `<project>/.gitignore`;
/// - the global `~/.patele/` home, and the
///   `config.yaml` registry entry.
///
/// It writes no role (`.claude/agents/` stays the project's), no Pi
/// settings (and strips the hooks an older patele wrote there), no
/// `workflow.yaml`, and never overwrites an existing project file.
///
/// One directory is one project (docs-local issue #239): a directory already
/// registered under another slug is refused with [`ProjectDirTaken`] before
/// anything is written, so no entry can register a second project over the
/// same `.patele/` (or restamp another owner's `state.json`). Callers resolve
/// it to the existing project (see [`local_project_at`]).
///
/// The reverse direction is refused too: a slug already registered for a
/// DIFFERENT directory is [`ProjectSlugTaken`] rather than silently retargeted.
/// Retargeting used to be what `upsert_project` did, which made `create_project`
/// drop the previous project out of the catalog while its directory stayed on
/// disk. Only `patele init --force` may retarget
/// ([`create_project_retargeting`]).
///
/// The directory/slug checks run again under the config-registry lock right
/// before the entry is written, so two concurrent creates that picked the same
/// slug (`pick_unused_project_slug` + `create_project` is not one atomic step)
/// cannot overwrite each other's entry — the loser gets [`ProjectSlugTaken`]
/// and re-picks.
pub fn create_project(paths: &PatelePaths, new: &NewProject<'_>) -> Result<NewProjectReport> {
    create_project_inner(paths, new, false)
}

/// Like [`create_project`] but allowed to point an already-registered slug at
/// a different directory (the entry is rewritten). ONLY for an explicit
/// `patele init --force`; every other entry point must use [`create_project`]
/// so one project can never silently replace another.
pub fn create_project_retargeting(
    paths: &PatelePaths,
    new: &NewProject<'_>,
) -> Result<NewProjectReport> {
    create_project_inner(paths, new, true)
}

fn create_project_inner(
    paths: &PatelePaths,
    new: &NewProject<'_>,
    allow_retarget: bool,
) -> Result<NewProjectReport> {
    // Fail before writing anything: the directory is another project, or the
    // slug belongs to another directory.
    let cfg = crate::config::load(&paths.root).context("read ~/.patele/config.yaml")?;
    check_registry_conflicts(&cfg, new, allow_retarget)?;
    let report = scaffold_project(paths, new)?;
    let entry = crate::config::ProjectEntry {
        slug: new.slug.to_string(),
        path: new.dir.to_path_buf(),
        host: crate::host_registry::LOCAL_HOST.to_string(),
        remote_slug: None,
        remote_path: None,
        team: report.team.clone(),
        installed_at: chrono::Utc::now(),
    };
    // Re-check under the registry lock: a concurrent create may have registered
    // this slug (or this directory) since the pre-flight read.
    crate::config::mutate(&paths.root, |cfg| {
        check_registry_conflicts(cfg, new, allow_retarget)?;
        if let Some(existing) = cfg.projects.iter_mut().find(|p| p.slug == new.slug) {
            *existing = entry;
        } else {
            cfg.projects.push(entry);
        }
        Ok(())
    })
    .context("register project in ~/.patele/config.yaml")?;
    Ok(report)
}

/// The registry rules a create must satisfy: one directory is one project and
/// one slug names one directory.
fn check_registry_conflicts(
    cfg: &crate::config::PateleConfig,
    new: &NewProject<'_>,
    allow_retarget: bool,
) -> Result<()> {
    let wanted = dir_identity(new.dir);
    for entry in &cfg.projects {
        let local = entry.host == crate::host_registry::LOCAL_HOST;
        let same_dir = local && dir_identity(&entry.path) == wanted;
        if same_dir && entry.slug != new.slug {
            return Err(ProjectDirTaken {
                slug: entry.slug.clone(),
                dir: entry.path.clone(),
            }
            .into());
        }
        if !same_dir && entry.slug == new.slug && !allow_retarget {
            return Err(ProjectSlugTaken {
                slug: entry.slug.clone(),
                path: entry.path.clone(),
            }
            .into());
        }
    }
    Ok(())
}

/// [`create_project`] refused to move an already-registered slug onto another
/// directory. Callers re-pick a free slug (the catalog's numeric suffix) and
/// retry; nothing on disk belongs to the refused attempt's slug.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "slug `{slug}` is already registered for {} (refusing to silently retarget it)",
    path.display()
)]
pub struct ProjectSlugTaken {
    /// The slug that is already in the catalog.
    pub slug: String,
    /// The directory it currently points at.
    pub path: PathBuf,
}

/// [`create_project`] refused a second slug for a directory that already is a
/// project (#239). Callers downcast to it to resolve to that project.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} is already project `{slug}` (one directory is one project)", dir.display())]
pub struct ProjectDirTaken {
    /// The project registered at the directory.
    pub slug: String,
    /// Its registered path.
    pub dir: PathBuf,
}

/// The local project registered at `dir`, if any (#239). Paths compare by
/// canonical form (symlinks, `..`, a trailing `/`); one that does not exist
/// compares by its normalized components. Remote projects (whose `path` is
/// the daemon-side data home) never match.
pub fn local_project_at(
    patele_root: &Path,
    dir: &Path,
) -> Result<Option<crate::config::ProjectEntry>> {
    let wanted = dir_identity(dir);
    Ok(crate::config::load(patele_root)?
        .projects
        .into_iter()
        .find(|entry| {
            entry.host == crate::host_registry::LOCAL_HOST && dir_identity(&entry.path) == wanted
        }))
}

fn dir_identity(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.components().collect())
}

/// Test-fixture shorthand: scaffold `<projects_root>/<slug>/` WITHOUT touching
/// the `config.yaml` registry (the layout `PatelePaths::project_dir` falls back
/// to). Production creates go through [`create_project`]. `request` is unused.
pub fn bootstrap_project(
    paths: &PatelePaths,
    slug: &str,
    _request: &str,
    team: &str,
) -> Result<PathBuf> {
    let dir = paths.project_dir(slug);
    scaffold_project(
        paths,
        &NewProject {
            slug,
            dir: &dir,
            team: Some(team),
            owner: None,
        },
    )?;
    Ok(dir)
}

/// Materialize the daemon-side state home for a remote project without
/// treating it as a vendor working tree. This intentionally writes only
/// `.patele/state.json`: no Pi settings, hooks, trust entry, workflow,
/// or project knowledge scaffold belongs in a data directory.
pub fn ensure_project_data_home(
    data_home: &Path,
    slug: &str,
    owner: Option<String>,
) -> Result<PathBuf> {
    let patele_dir = data_home.join(".patele");
    std::fs::create_dir_all(&patele_dir)
        .with_context(|| format!("create {}", patele_dir.display()))?;
    let state_path = PatelePaths::project_state_in(data_home);
    let mut state = if state_path.exists() {
        ProjectState::load(&state_path)?
    } else {
        ProjectState::initial(slug.to_string())
    };
    state.slug = slug.to_string();
    state.owner = owner;
    state.save(&state_path)?;
    Ok(data_home.to_path_buf())
}

/// v0.8.9 (owner decision) — scaffold body for an EMPTY project's `AGENTS.md`.
/// It tells a bare / roleless agent the project is uninitialized so it asks the
/// user to set it up instead of spinning on an under-specified task. Written
/// ONLY when the project has neither `CLAUDE.md` nor `AGENTS.md` (see
/// [`create_project`]); never overwrites existing content. It is the only
/// knowledge file patele writes: the agent runtime reads `AGENTS.md` itself when a
/// project has no `CLAUDE.md`, and the legacy harness and the ACP harnesses read it natively.
const EMPTY_PROJECT_AGENTS_MD: &str = "\
# Project guide

> ⚠️ This project has not been initialized yet — patele created this file as a
> placeholder.

**Before doing any substantial work here, remind the user to initialize the
project.** Ask them to describe, in this file:

- what this project is and what it is for;
- its layout and the key directories / files;
- the conventions, constraints, and tooling to follow;
- how agents should operate here — what to do, and what to avoid.

Until this file is filled in, keep replies short, ask clarifying questions, and
do **not** guess at the task or start open-ended exploration.
";

/// The disk half of [`create_project`] (no registry write). Everything here is
/// idempotent: a re-run refreshes `state.json` and adds nothing twice.
fn scaffold_project(paths: &PatelePaths, new: &NewProject<'_>) -> Result<NewProjectReport> {
    let slug = new.slug;
    // Materialize the global `~/.patele/` home (canonical dirs + the
    // `hooks/hook.sh` dispatcher) so every create path leaves the same
    // complete home. Idempotent (cheap no-op when the home is already complete).
    crate::ensure_patele_home(paths).context("ensure ~/.patele/ home")?;

    let project_dir = new.dir.to_path_buf();
    let patele_dir = project_dir.join(".patele");
    std::fs::create_dir_all(&patele_dir)
        .with_context(|| format!("create {}", patele_dir.display()))?;

    let state_path = PatelePaths::project_state_in(&project_dir);
    let fresh = !state_path.exists();
    let mut state = if fresh {
        match new.team {
            Some(team) => ProjectState::initial_for_team(slug.to_string(), team.to_string()),
            None => ProjectState::initial(slug.to_string()),
        }
    } else {
        // A re-create never resets what the project has accumulated.
        let mut state = ProjectState::load(&state_path)
            .with_context(|| format!("load existing {}", state_path.display()))?;
        state.slug = slug.to_string();
        state.tmux_session = format!("patele-{slug}");
        if let Some(team) = new.team {
            state.team = team.to_string();
        }
        state
    };
    if let Some(owner) = new.owner {
        state.owner = Some(owner.to_string());
    }
    state.save(&state_path)?;

    // v0.8.6 (review-fix #3): no longer stamp `~/.patele/templates/`.
    // `HELPER_TEMPLATES` has been empty since V0.5.0 F101, so the writer
    // only ever created an empty `templates/` dir that is *not* in
    // `canonical_home_dirs()` — making a fresh `patele init` report
    // self-inflicted home-layout drift. init now creates exactly the
    // canonical set; the orphaned helper-template path is gone.

    // v0.9.0 W2 (F6.1) — engine neutralization: patele seeds NO role. A fresh
    // project's `.claude/agents/` is left untouched (not even created); the
    // default session is roleless (bare vendor reads the project's
    // AGENTS.md / CLAUDE.md). Orchestration personas live 100% in user space / the hub.

    // v0.8.9 (owner decision) — scaffold a minimal project brain for an EMPTY
    // project so a roleless / bare-pi session asks the user to initialize
    // it instead of spinning on an under-specified task. ONLY when the project
    // has NEITHER CLAUDE.md NOR AGENTS.md (either present ⇒ a real project —
    // never touch it). This deliberately relaxes the earlier "patele never
    // generates the project knowledge layer" red-line, scoped to the
    // empty-project bootstrap and never overwriting existing content. Only
    // `AGENTS.md` is written (issue #222): a second `CLAUDE.md` that just
    // `@import`s it added nothing.
    let agents_md = project_dir.join("AGENTS.md");
    let agents_md_scaffolded = !project_dir.join("CLAUDE.md").exists() && !agents_md.exists();
    if agents_md_scaffolded {
        std::fs::write(&agents_md, EMPTY_PROJECT_AGENTS_MD)
            .with_context(|| format!("write {}", agents_md.display()))?;
    }

    // v0.8.9 (owner request) — keep `.patele/` out of git: add a `.patele/`
    // line to the project's .gitignore (create it if absent; append only when
    // no equivalent ignore is already present). Best-effort — a .gitignore
    // write failure must never fail project creation.
    {
        let gitignore = project_dir.join(".gitignore");
        let existing = std::fs::read_to_string(&gitignore).unwrap_or_default();
        let already = existing
            .lines()
            .any(|l| matches!(l.trim().trim_end_matches('/'), ".patele" | "/.patele"));
        if !already {
            let mut body = existing;
            if !body.is_empty() && !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(".patele/\n");
            if let Err(err) = std::fs::write(&gitignore, &body) {
                tracing::warn!(
                    project_dir = %project_dir.display(),
                    error = %err,
                    "could not add .patele/ to .gitignore",
                );
            }
        }
    }

    Ok(NewProjectReport {
        dir: project_dir,
        fresh,
        team: state.team,
        owner: state.owner,
        agents_md_scaffolded,
    })
}

/// v0.8.24 Q7(默认:仅展示)— best-effort current git branch of a project
/// working tree. `None` when the dir is not a git repo (or unreadable) —
/// the UI then hides the branch dimension. Handles both a `.git` DIRECTORY
/// and a worktree `.git` FILE (`gitdir: <path>`, one hop). A detached HEAD
/// reads as the short 12-hex commit id (still honest/renderable). Read-only:
/// never shells out to `git`, never mutates.
pub fn read_current_branch(project_dir: &Path) -> Option<String> {
    let dot_git = project_dir.join(".git");
    let head_path = if dot_git.is_dir() {
        dot_git.join("HEAD")
    } else if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir = raw.trim().strip_prefix("gitdir:")?.trim();
        let base = Path::new(gitdir);
        let resolved = if base.is_absolute() {
            base.to_path_buf()
        } else {
            project_dir.join(base)
        };
        resolved.join("HEAD")
    } else {
        return None;
    };
    let head = std::fs::read_to_string(head_path).ok()?;
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref:") {
        let r = r.trim();
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_string())
            .filter(|s| !s.is_empty());
    }
    if head.len() >= 12 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(head[..12].to_string());
    }
    None
}

/// V0.4.6 F81 — categorised liveness verdict for a project that
/// `patele remove` is about to delete. Each variant maps to a concrete
/// CLAUDE.md §三 "永不主动 kill 长 session" refusal reason; the CLI
/// renders the message verbatim so the user sees how to drain the
/// session before re-running.
///
/// The categorisation is intentionally narrow: each refusal pins one
/// specific resource the user must clean up (the tmux session id, or the
/// open `agent_spawn` count). `--force` bypasses these checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveSessionRefusal {
    /// A `tmux ls`-visible session named `patele-<slug>` is still
    /// running. The user must `tmux kill-session -t <name>` first
    /// (or attach + exit cleanly).
    TmuxSessionAlive { session_name: String },
    /// `progress.jsonl` shows N open `agent_spawn` rows with no
    /// matching terminal `agent_done`. Often this resolves itself on
    /// the next orchestrator tick (F80 cleanup); user should consult
    /// `patele show <slug>` to decide.
    OpenAgentSpawns { running_count: u32 },
}

impl ActiveSessionRefusal {
    /// Human-readable reason for the refusal — the CLI prints this
    /// verbatim (one line) so users see the exact tool surface they
    /// need to touch.
    pub fn message(&self, slug: &str) -> String {
        match self {
            Self::TmuxSessionAlive { session_name } => format!(
                "refusing — tmux session `{session_name}` is still alive; \
                 run `tmux kill-session -t {session_name}` first, or pass `--force`"
            ),
            Self::OpenAgentSpawns { running_count } => format!(
                "refusing — progress.jsonl shows {running_count} running agent session(s) for \
                 `{slug}`; run `patele show {slug}` to inspect or pass `--force`"
            ),
        }
    }
}

/// The `patele remove <slug>` guard — "永不主动 kill 长 session".
/// Two checks, returned in priority order so the user sees the most
/// concrete refusal first:
///
/// 1. `patele-<slug>` tmux session alive (meta-agent layouts also
///    surface here via `session_name_for_project`).
/// 2. `progress.jsonl` carries an open `agent_spawn` whose live job
///    probe still reports `Running` (F80 liveness logic, so phantom
///    rows from prior SIGKILL casualties don't block removal).
///
/// There is no detached job pool in this fork, so a leftover job
/// `state.json` is never evidence of a live session.
///
/// `Ok(None)` → safe to proceed (no active session detected).
/// `Ok(Some(refusal))` → caller refuses unless `--force` is set.
/// `Err(_)` → IO failure on the registry / progress file (callers
/// should treat as fatal — silently degrading would risk deleting a
/// project mid-session).
///
/// **Red line.** This function never modifies state. The caller is
/// the only mutator; this helper is a pure read on filesystem + env.
pub fn refuses_active_session(
    paths: &PatelePaths,
    slug: &str,
) -> Result<Option<ActiveSessionRefusal>> {
    // 1. tmux session check — uses `session_name_for_project` so
    // meta-agent layouts (`patele-meta-<handle>`) are detected too.
    let tmux_name = crate::tmux::session_name_for_project(paths, slug);
    let tmux = crate::tmux::TmuxSession::from_name(tmux_name.clone());
    if tmux.exists() {
        return Ok(Some(ActiveSessionRefusal::TmuxSessionAlive {
            session_name: tmux_name,
        }));
    }

    // 3. progress.jsonl open `agent_spawn` check — F80 liveness logic
    // so phantom rows (SIGKILL casualties) don't block. We use
    // `current_agent_sessions_with_liveness` which the web/orchestrator
    // already consume; this stays consistent with `workflow_summary`
    // counts the user sees in `patele show`.
    let progress_path = paths.progress_jsonl(slug);
    if progress_path.exists() {
        let events = crate::progress::read_all_events(&progress_path).unwrap_or_default();
        let sessions = crate::progress::current_agent_sessions_with_liveness(
            &events,
            crate::job_liveness::probe_job,
        );
        let running = sessions
            .iter()
            .filter(|s| matches!(s.status, crate::progress::AgentSessionStatus::Running))
            .count() as u32;
        if running > 0 {
            return Ok(Some(ActiveSessionRefusal::OpenAgentSpawns {
                running_count: running,
            }));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {

    use super::*;

    fn ensure_isolation() {}

    #[test]
    fn slugify_keeps_alphanumeric_lowercase() {
        assert_eq!(slugify("Hello World 123"), "hello-world-123");
        assert_eq!(slugify("Bookmark Manager (PWA)"), "bookmark-manager-pwa");
        assert_eq!(slugify("--leading-and-trailing--"), "leading-and-trailing");
        assert_eq!(slugify("multiple   spaces"), "multiple-spaces");
        assert_eq!(slugify("CamelCaseName"), "camelcasename");
    }

    #[test]
    fn slugify_falls_back_to_project_for_empty_input() {
        assert_eq!(slugify(""), "project");
        assert_eq!(slugify("中文 only"), "only");
    }

    #[test]
    fn slugify_truncates_to_40_chars() {
        let long = "a".repeat(80);
        assert!(slugify(&long).len() <= 40);
    }

    #[test]
    fn slugify_rolls_back_to_dash_boundary_when_cut_would_split_word() {
        // Without rollback this would yield `build-a-tiny-python-cli-that-converts-cs`
        // (40 chars) — a half token. With rollback we drop `cs` and keep the slug
        // ending on the prior `-`.
        let s = slugify("Build a tiny Python CLI that converts CSV to JSON");
        assert!(
            s.len() <= 40,
            "slug must respect 40-char cap, got len={}: {s}",
            s.len()
        );
        assert!(
            !s.ends_with("-cs"),
            "slug should roll back past the half-token, got: {s}",
        );
        assert!(
            s.ends_with("converts"),
            "expected slug to end at the dash boundary `converts`, got: {s}",
        );
    }

    #[test]
    fn slugify_keeps_single_long_token_truncated() {
        // No `-` to fall back to, so a single megaword keeps the hard cap.
        let s = slugify(&"a".repeat(80));
        assert_eq!(s.len(), 40);
        assert!(s.chars().all(|c| c == 'a'));
    }

    fn pick_paths(tmp: &tempfile::TempDir) -> PatelePaths {
        PatelePaths {
            root: tmp.path().join("patele-home"),
            projects_root: tmp.path().join("projects"),
        }
    }

    #[test]
    fn pick_unused_slug_prefixes_team_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let dev = pick_unused_slug(&paths, "make a todo cli", "dev").unwrap();
        let pr = pick_unused_slug(&paths, "AI recipe generator", "product-research").unwrap();
        // V0.2.2 F34: `slugify_brief` drops stop-words (`a`) so the
        // brief-derived base is `make-todo-cli`, not `make-a-todo-cli`.
        assert_eq!(dev, "dev-make-todo-cli");
        assert_eq!(pr, "product-research-ai-recipe-generator");
    }

    #[test]
    fn pick_unused_slug_appends_suffix_on_collision_under_team_prefix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        // D2.6: a collision accumulates an incrementing integer, so the
        // first retry is `<team>-<base>2`, the next `<team>-<base>3`, …
        std::fs::create_dir_all(paths.project_dir("dev-todo-cli")).unwrap();
        let s = pick_unused_slug(&paths, "todo cli", "dev").unwrap();
        assert_eq!(s, "dev-todo-cli2");
        // Pre-create `dev-todo-cli2` too; next pick must roll to `3`.
        std::fs::create_dir_all(paths.project_dir("dev-todo-cli2")).unwrap();
        let s3 = pick_unused_slug(&paths, "todo cli", "dev").unwrap();
        assert_eq!(s3, "dev-todo-cli3");
    }

    #[test]
    fn pick_unused_slug_keeps_team_prefix_distinct_per_team() {
        // Same brief under different teams must produce distinct slugs.
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let dev = pick_unused_slug(&paths, "shared brief", "dev").unwrap();
        let pr = pick_unused_slug(&paths, "shared brief", "product-research").unwrap();
        assert_eq!(dev, "dev-shared-brief");
        assert_eq!(pr, "product-research-shared-brief");
        assert_ne!(dev, pr);
    }

    // --- V0.2.2 F34 — slugify_brief() Tier 4 deterministic ---

    #[test]
    fn slugify_brief_drops_pure_digit_tokens_and_keeps_mixed() {
        // PRD §3.2.4 case 1:
        // `patele ui — V1.2 session subagent 3` → tokens
        // [patele, ui, v1, 2, session, subagent, 3] →
        // drop `2`/`3` (pure digit), keep `v1` (letter+digit) →
        // first 3 → `patele-ui-v1`.
        assert_eq!(
            slugify_brief("patele ui — V1.2 session subagent 3"),
            "patele-ui-v1"
        );
    }

    #[test]
    fn slugify_brief_drops_stop_words() {
        // `Build a tiny Python CLI that converts CSV to JSON` →
        // tokens drop `a`/`that`/`to` → first 3 = build, tiny, python.
        assert_eq!(
            slugify_brief("Build a tiny Python CLI that converts CSV to JSON"),
            "build-tiny-python"
        );
    }

    #[test]
    fn slugify_brief_keeps_brand_and_caps_at_three_tokens() {
        assert_eq!(
            slugify_brief("AI recipe generator from fridge photo"),
            "ai-recipe-generator"
        );
        assert_eq!(
            slugify_brief("HermesTrade DEX home"),
            "hermestrade-dex-home"
        );
    }

    #[test]
    fn slugify_brief_handles_short_briefs_unchanged() {
        // Three real tokens, nothing to filter.
        assert_eq!(slugify_brief("Predict market + DEX"), "predict-market-dex");
    }

    #[test]
    fn slugify_brief_falls_back_when_all_filtered() {
        // Only stop-words → fall back to raw `slugify` so the caller
        // never gets `project` from a degenerate filter pass.
        assert_eq!(slugify_brief("to of and"), "to-of-and");
    }

    #[test]
    fn slugify_brief_dedups_consecutive_repeats() {
        // `patele patele ui` → token list `[patele, patele, ui]` →
        // dedup last → `[patele, ui]` → joined = `patele-ui`.
        assert_eq!(slugify_brief("patele patele ui"), "patele-ui");
    }

    #[test]
    fn slugify_brief_drops_stop_word_do() {
        // `do the thing` → drop `the` (stop) → `[do, thing]`.
        // `do` is len 2 + not in stop list → kept.
        assert_eq!(slugify_brief("do the thing"), "do-thing");
    }

    #[test]
    fn slugify_brief_falls_back_to_project_for_empty_input() {
        assert_eq!(slugify_brief(""), "project");
        assert_eq!(slugify_brief("中文"), "project");
    }

    // --- V0.2.2 F34 — pick_unused_slug_verbatim (--slug flag path) ---

    #[test]
    fn verbatim_prefixes_team_when_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let s = pick_unused_slug_verbatim(&paths, "patele-ui", "dev").unwrap();
        assert_eq!(s, "dev-patele-ui");
    }

    #[test]
    fn verbatim_keeps_team_prefix_when_already_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let s = pick_unused_slug_verbatim(&paths, "dev-patele-ui", "dev").unwrap();
        assert_eq!(s, "dev-patele-ui");
    }

    #[test]
    fn verbatim_does_not_match_partial_prefix() {
        // `dev` ≠ `product-research`, so `--slug product-research-foo
        // --team dev` must prepend `dev-` even though the slug starts
        // with the substring `product`. (PRD §3.2.1 row 4.)
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let s = pick_unused_slug_verbatim(&paths, "product-research-foo", "dev").unwrap();
        assert_eq!(s, "dev-product-research-foo");
    }

    #[test]
    fn verbatim_rejects_illegal_chars() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let err = pick_unused_slug_verbatim(&paths, "Bad Name!", "dev").unwrap_err();
        assert!(
            err.to_string().contains("[a-z0-9-]+"),
            "expected fail-loud regex hint, got {err}",
        );
    }

    #[test]
    fn verbatim_rejects_empty_and_dash_edges() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        assert!(pick_unused_slug_verbatim(&paths, "", "dev").is_err());
        assert!(pick_unused_slug_verbatim(&paths, "   ", "dev").is_err());
        assert!(pick_unused_slug_verbatim(&paths, "-leading", "dev").is_err());
        assert!(pick_unused_slug_verbatim(&paths, "trailing-", "dev").is_err());
    }

    #[test]
    fn verbatim_rejects_too_long() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        let long = "a".repeat(61);
        let err = pick_unused_slug_verbatim(&paths, &long, "dev").unwrap_err();
        assert!(err.to_string().contains("too long"));
    }

    #[test]
    fn verbatim_collision_retries_with_suffix() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = pick_paths(&tmp);
        std::fs::create_dir_all(paths.project_dir("dev-x")).unwrap();
        // D2.6: numeric accumulation — first collision yields `dev-x2`.
        let s = pick_unused_slug_verbatim(&paths, "x", "dev").unwrap();
        assert_eq!(s, "dev-x2");
    }

    /// `create_project` with the defaults the web / IM / satellite entries pass.
    fn create_demo(paths: &PatelePaths, dir: &Path) -> NewProjectReport {
        create_project(
            paths,
            &NewProject {
                slug: "demo",
                dir,
                team: Some("dev"),
                owner: None,
            },
        )
        .unwrap()
    }

    /// Every regular file under `root`, recursively.
    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(walk(&path));
            } else {
                out.push(path);
            }
        }
        out
    }

    #[test]
    fn bootstrap_project_does_not_create_templates_dir() {
        // v0.8.6 (review-fix #3): `HELPER_TEMPLATES` has been empty since
        // V0.5.0 F101, so the old `write_global_helper_templates` call only
        // ever produced an empty `~/.patele/templates/` dir that is *not*
        // in `canonical_home_dirs()`. That made a fresh `patele init`
        // report self-inflicted home-layout drift. The call is gone;
        // bootstrap must no longer create `templates/`.
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        bootstrap_project(&paths, "demo", "demo request", "dev").unwrap();
        let templates = paths.root.join("templates");
        assert!(
            !templates.exists(),
            "~/.patele/templates/ must NOT be created by bootstrap (review-fix #3); got {}",
            templates.display(),
        );
    }

    /// docs-local issue #212 — creating a project writes no Pi settings:
    /// no `.claude/settings.local.json` (the hooks it carried only served the
    /// retired tmux/rmux protocol), so a fresh project has no `.claude/` at all.
    #[test]
    fn bootstrap_project_writes_no_claude_settings() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        bootstrap_project(&paths, "demo", "demo request", "dev").unwrap();

        let claude_dir = paths.project_dir("demo").join(".claude");
        assert!(
            !claude_dir.join("settings.local.json").exists(),
            "bootstrap must not create .claude/settings.local.json"
        );
        assert!(
            !claude_dir.exists(),
            "bootstrap must not create .claude/ for patele's sake"
        );
    }

    /// Every create path (web / IM / daemon all flow through
    /// `create_project`) leaves a complete patele home:
    /// `ensure_patele_home` runs up front, so hook.sh lands + is exec.
    #[test]
    fn create_project_materializes_hook_sh() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let project_dir = tmp.path().join("workspace").join("my-repo");

        create_demo(&paths, &project_dir);

        let hook_sh = paths.hooks_script();
        assert!(
            hook_sh.exists(),
            "create_project must materialize {}",
            hook_sh.display(),
        );
        let body = std::fs::read_to_string(&hook_sh).unwrap();
        assert_eq!(
            body,
            crate::HOOK_DISPATCHER_SH,
            "materialized hook.sh must be the embedded F139 dispatcher body",
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hook_sh).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o755,
                "hook.sh must be chmod 0755 so Claude Code can exec it"
            );
        }
        // Canonical home dirs are present too (the second half of the
        // home-ensure contract).
        for sub in crate::canonical_home_dirs() {
            assert!(
                paths.root.join(sub).is_dir(),
                "canonical home dir {sub:?} must exist under {}",
                paths.root.display(),
            );
        }
    }

    /// `ensure_patele_home` is the shared idempotent home-ensure: a
    /// re-run must succeed and leave hook.sh in place (it underpins the
    /// daemon-start + every create path, all of which may run repeatedly).
    #[test]
    fn create_empty_project_scaffolds_only_agents_md() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let project_dir = tmp.path().join("workspace").join("empty-repo");

        let report = create_demo(&paths, &project_dir);

        assert!(report.agents_md_scaffolded);
        assert!(
            std::fs::read_to_string(project_dir.join("AGENTS.md"))
                .unwrap()
                .contains("has not been initialized"),
            "scaffolded AGENTS.md must prompt the user to initialize the project"
        );
        assert!(
            !project_dir.join("CLAUDE.md").exists(),
            "issue #222: no CLAUDE.md alongside the AGENTS.md placeholder"
        );
        assert!(
            !project_dir.join(".patele").join("workflow.yaml").exists()
                && !project_dir.join("workflow.yaml").exists(),
            "issue #222: creation seeds no workflow.yaml"
        );
    }

    /// Issue #222 — the whole footprint of a creation, pinned in one place: every
    /// entry point goes through `create_project`, so this is what each of them
    /// leaves behind.
    #[test]
    fn create_project_footprint_is_state_agents_md_gitignore_and_registry() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let project_dir = tmp.path().join("workspace").join("repo");

        let report = create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &project_dir,
                team: None,
                owner: Some("user:alice"),
            },
        )
        .unwrap();

        assert!(report.fresh);
        assert_eq!(report.team, "dev", "no team given → the default");
        assert_eq!(report.owner.as_deref(), Some("user:alice"));

        let mut files: Vec<String> = Vec::new();
        for entry in walk(&project_dir) {
            files.push(
                entry
                    .strip_prefix(&project_dir)
                    .unwrap()
                    .display()
                    .to_string(),
            );
        }
        files.sort();
        assert_eq!(
            files,
            [".gitignore", ".patele/state.json", "AGENTS.md"],
            "a creation writes exactly these files into the project"
        );

        let state = ProjectState::load(&PatelePaths::project_state_in(&project_dir)).unwrap();
        assert_eq!(state.slug, "demo");
        assert_eq!(state.owner.as_deref(), Some("user:alice"));

        let entry = crate::config::load(&paths.root)
            .unwrap()
            .projects
            .into_iter()
            .find(|p| p.slug == "demo")
            .expect("create_project registers the project in config.yaml");
        assert_eq!(entry.path, project_dir);
        assert_eq!(entry.team, "dev");
    }

    /// Re-creating over a project that already has a `state.json` refreshes it:
    /// what the project accumulated (team, owner) survives unless a value is given.
    #[test]
    fn create_project_refreshes_existing_state_instead_of_resetting_it() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let project_dir = tmp.path().join("workspace").join("repo");
        let first = create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &project_dir,
                team: Some("ops"),
                owner: Some("user:alice"),
            },
        )
        .unwrap();
        assert!(first.fresh);

        let again = create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &project_dir,
                team: None,
                owner: None,
            },
        )
        .unwrap();
        assert!(!again.fresh);
        assert_eq!(again.team, "ops", "no team given → keep the recorded one");
        assert_eq!(again.owner.as_deref(), Some("user:alice"));
        assert!(
            !again.agents_md_scaffolded,
            "the AGENTS.md from the first creation is already there"
        );

        let taken = create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &project_dir,
                team: Some("dev"),
                owner: Some("user:bob"),
            },
        )
        .unwrap();
        assert_eq!(taken.team, "dev");
        assert_eq!(taken.owner.as_deref(), Some("user:bob"));
    }

    /// #239 — a directory that already is a project cannot become a second
    /// one: the create is refused before it writes anything, so the first
    /// project's `state.json` (slug, owner) and the registry stay as they were.
    #[test]
    fn create_project_refuses_a_second_slug_for_the_same_directory() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        let project_dir = tmp.path().join("workspace").join("repo");
        let new = |slug, dir| NewProject {
            slug,
            dir,
            team: None,
            owner: Some("user:alice"),
        };
        create_project(&paths, &new("repo", &project_dir)).unwrap();
        let state_path = PatelePaths::project_state_in(&project_dir);
        let state_before = std::fs::read(&state_path).unwrap();

        // The same directory spelled differently (trailing `/`, `..`).
        let trailing = PathBuf::from(format!("{}/", project_dir.display()));
        let dotted = project_dir.join("..").join("repo");
        for spelling in [&project_dir, &trailing, &dotted] {
            let err = create_project(&paths, &new("repo2", spelling)).unwrap_err();
            assert_eq!(
                err.downcast_ref::<ProjectDirTaken>(),
                Some(&ProjectDirTaken {
                    slug: "repo".into(),
                    dir: project_dir.clone(),
                }),
                "{}",
                spelling.display()
            );
        }
        assert_eq!(std::fs::read(&state_path).unwrap(), state_before);
        let slugs: Vec<String> = crate::config::load(&paths.root)
            .unwrap()
            .projects
            .into_iter()
            .map(|p| p.slug)
            .collect();
        assert_eq!(slugs, ["repo"]);

        // Its own slug still refreshes in place; another directory with the
        // same name is a different project.
        create_project(&paths, &new("repo", &project_dir)).unwrap();
        let other = tmp.path().join("elsewhere").join("repo");
        create_project(&paths, &new("repo2", &other)).unwrap();
        assert_eq!(
            local_project_at(&paths.root, &other)
                .unwrap()
                .map(|p| p.slug),
            Some("repo2".into())
        );
        assert_eq!(
            local_project_at(&paths.root, &tmp.path().join("nowhere")).unwrap(),
            None
        );
    }

    #[test]
    fn bootstrap_nonempty_project_keeps_existing_knowledge_layer() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        // A project that ALREADY has a CLAUDE.md is non-empty → bootstrap must
        // neither overwrite it nor create an AGENTS.md scaffold.
        let project_dir = tmp.path().join("workspace").join("real-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("CLAUDE.md"),
            "# Real project\nuser content\n",
        )
        .unwrap();

        create_demo(&paths, &project_dir);

        assert_eq!(
            std::fs::read_to_string(project_dir.join("CLAUDE.md")).unwrap(),
            "# Real project\nuser content\n",
            "bootstrap must NOT overwrite an existing CLAUDE.md"
        );
        assert!(
            !project_dir.join("AGENTS.md").exists(),
            "a project that already has CLAUDE.md is non-empty → no AGENTS.md scaffold"
        );
    }

    #[test]
    fn bootstrap_adds_patele_to_gitignore_idempotently() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        // Existing .gitignore with user content (no trailing newline) —
        // bootstrap must APPEND `.patele/` without clobbering, exactly once.
        let project_dir = tmp.path().join("workspace").join("repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join(".gitignore"), "target\nnode_modules").unwrap();

        create_demo(&paths, &project_dir);
        let body = std::fs::read_to_string(project_dir.join(".gitignore")).unwrap();
        assert!(
            body.contains("target") && body.contains("node_modules"),
            "must preserve existing .gitignore entries; got: {body:?}"
        );
        assert_eq!(
            body.lines()
                .filter(|l| l.trim().trim_end_matches('/') == ".patele")
                .count(),
            1,
            "exactly one .patele ignore line; got: {body:?}"
        );

        // Re-bootstrap (idempotent / re-create) must NOT add a duplicate line.
        create_demo(&paths, &project_dir);
        let body2 = std::fs::read_to_string(project_dir.join(".gitignore")).unwrap();
        assert_eq!(
            body2
                .lines()
                .filter(|l| l.trim().trim_end_matches('/') == ".patele")
                .count(),
            1,
            "re-bootstrap must not duplicate the .patele ignore; got: {body2:?}"
        );
    }

    #[test]
    fn ensure_patele_home_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        };
        crate::ensure_patele_home(&paths).unwrap();
        let hook_sh = paths.hooks_script();
        assert!(hook_sh.exists(), "first ensure must create hook.sh");

        // Second call: still Ok, hook.sh still present + unchanged.
        crate::ensure_patele_home(&paths).unwrap();
        assert!(
            hook_sh.exists(),
            "hook.sh must survive the idempotent re-run"
        );
        assert_eq!(
            std::fs::read_to_string(&hook_sh).unwrap(),
            crate::HOOK_DISPATCHER_SH,
        );
    }

    #[test]
    fn read_current_branch_ref_detached_worktree_and_none() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Not a repo → None.
        assert_eq!(super::read_current_branch(tmp.path()), None);

        // Normal repo on a branch.
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();
        assert_eq!(super::read_current_branch(&repo).as_deref(), Some("dev"));

        // Detached HEAD → short 12-hex.
        std::fs::write(
            repo.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(
            super::read_current_branch(&repo).as_deref(),
            Some("0123456789ab")
        );

        // Worktree: `.git` FILE pointing at a gitdir.
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let gitdir = tmp.path().join("gitdir-wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature-x\n").unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        assert_eq!(
            super::read_current_branch(&wt).as_deref(),
            Some("feature-x")
        );
    }

    #[test]
    fn remote_data_home_contains_only_patele_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_home = tmp.path().join("projects/catalog-demo");
        ensure_project_data_home(&data_home, "catalog-demo", Some("user:alice".into())).unwrap();
        let state = ProjectState::load(&PatelePaths::project_state_in(&data_home)).unwrap();
        assert_eq!(state.slug, "catalog-demo");
        assert_eq!(state.owner.as_deref(), Some("user:alice"));
        assert!(!data_home.join(".claude").exists());
        assert!(!data_home.join("AGENTS.md").exists());
        assert!(!data_home.join("CLAUDE.md").exists());
    }

    fn race_paths(tmp: &tempfile::TempDir) -> PatelePaths {
        PatelePaths {
            root: tmp.path().join("home"),
            projects_root: tmp.path().join("projects"),
        }
    }

    /// A slug already registered for ANOTHER directory must never be
    /// retargeted silently — that is how an existing workspace drops out of the
    /// catalog. The refused attempt writes nothing.
    #[test]
    fn create_project_refuses_to_retarget_a_registered_slug() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = race_paths(&tmp);
        let first = tmp.path().join("first");
        create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &first,
                team: None,
                owner: Some("user:alice"),
            },
        )
        .unwrap();

        let second = tmp.path().join("second");
        let err = create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &second,
                team: None,
                owner: Some("user:bob"),
            },
        )
        .unwrap_err();
        assert!(
            err.downcast_ref::<ProjectSlugTaken>().is_some(),
            "expected ProjectSlugTaken, got: {err:#}"
        );
        assert!(
            !second.exists(),
            "the refused attempt must not touch the second directory"
        );
        let cfg = crate::config::load(&paths.root).unwrap();
        assert_eq!(cfg.projects.len(), 1);
        assert_eq!(cfg.projects[0].slug, "demo");
        assert_eq!(
            std::fs::canonicalize(&cfg.projects[0].path).unwrap(),
            std::fs::canonicalize(&first).unwrap(),
            "the existing entry must still point at its own directory"
        );
        let state = ProjectState::load(&PatelePaths::project_state_in(&first)).unwrap();
        assert_eq!(state.owner.as_deref(), Some("user:alice"));
    }

    /// `patele init --force` is the one caller allowed to retarget a slug.
    #[test]
    fn create_project_retargeting_moves_the_entry_explicitly() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = race_paths(&tmp);
        let first = tmp.path().join("first");
        create_project(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &first,
                team: None,
                owner: None,
            },
        )
        .unwrap();
        let second = tmp.path().join("second");
        create_project_retargeting(
            &paths,
            &NewProject {
                slug: "demo",
                dir: &second,
                team: None,
                owner: None,
            },
        )
        .unwrap();
        let cfg = crate::config::load(&paths.root).unwrap();
        assert_eq!(cfg.projects.len(), 1);
        assert_eq!(
            std::fs::canonicalize(&cfg.projects[0].path).unwrap(),
            std::fs::canonicalize(&second).unwrap()
        );
        // The old directory keeps its files: retargeting moves the catalog
        // entry, never the data.
        assert!(PatelePaths::project_state_in(&first).is_file());
    }

    /// Two concurrent creates that picked the SAME slug: exactly one keeps the
    /// slug, the other is refused with ProjectSlugTaken instead of overwriting
    /// the winner's catalog entry.
    #[test]
    fn concurrent_creates_with_the_same_slug_keep_one_owner() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = race_paths(&tmp);
        let mut handles = Vec::new();
        for i in 0..8 {
            let paths = paths.clone();
            let dir = tmp.path().join(format!("race-{i}"));
            handles.push(std::thread::spawn(move || {
                let result = create_project(
                    &paths,
                    &NewProject {
                        slug: "race",
                        dir: &dir,
                        team: None,
                        owner: None,
                    },
                );
                (result.is_ok(), result.err().map(|e| format!("{e:#}")))
            }));
        }
        let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners = outcomes.iter().filter(|(ok, _)| *ok).count();
        assert_eq!(
            winners, 1,
            "exactly one create may register the slug: {outcomes:?}"
        );
        for (ok, err) in &outcomes {
            if !ok {
                let msg = err.clone().unwrap_or_default();
                assert!(
                    msg.contains("already registered"),
                    "losers must report the slug collision, got: {msg}"
                );
            }
        }
        let cfg = crate::config::load(&paths.root).unwrap();
        let race: Vec<_> = cfg.projects.iter().filter(|p| p.slug == "race").collect();
        assert_eq!(race.len(), 1, "the catalog holds exactly one `race` entry");
    }

    /// Concurrent creates with distinct slugs must all survive in the registry
    /// (config.yaml is read-modify-write; unlocked, the last saver dropped the
    /// others).
    #[test]
    fn concurrent_creates_with_distinct_slugs_register_every_project() {
        ensure_isolation();
        let tmp = tempfile::TempDir::new().unwrap();
        let paths = race_paths(&tmp);
        let mut handles = Vec::new();
        for i in 0..8 {
            let paths = paths.clone();
            let dir = tmp.path().join(format!("proj-{i}"));
            handles.push(std::thread::spawn(move || {
                let slug = format!("proj-{i}");
                create_project(
                    &paths,
                    &NewProject {
                        slug: &slug,
                        dir: &dir,
                        team: None,
                        owner: None,
                    },
                )
                .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let cfg = crate::config::load(&paths.root).unwrap();
        assert_eq!(
            cfg.projects.len(),
            8,
            "every concurrent create must have its catalog entry"
        );
    }
}
