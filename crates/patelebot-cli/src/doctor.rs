//! Bare `patelebot doctor` readiness checkup.
//!
//! A bare invocation reports one consolidated row per agent plus patelebot and
//! project readiness advisories. It exits 1 only when the required `pi`
//! binary is missing; warnings are informational because daemon startup can
//! self-heal most of what they describe.
//!
//! Bare probes are read-only: doctor never starts or changes the daemon and
//! never writes vendor configuration. The explicit `--repair-progress` path
//! only rewrites corrupt patelebot-owned journals after preserving a backup.
//! `--verify-mcp` remains a separate dev/CI invariant handled by
//! `main::run_doctor` before this module is called.

use std::collections::{BTreeMap, BTreeSet};
use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use patelebot_core::host_registry::AgentProbeSpec;
use patelebot_core::PatelebotPaths;
use patelebot_harness::execution::{journal, progress_bridge};

/// Severity of one readiness check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::Skip => 1,
            Self::Warn => 2,
            Self::Fail => 3,
        }
    }

    fn worst(self, other: Self) -> Self {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }
}

/// One rendered checklist row.
struct CheckLine {
    status: CheckStatus,
    name: &'static str,
    detail: String,
}

impl CheckLine {
    fn new(status: CheckStatus, name: &'static str, detail: impl Into<String>) -> Self {
        debug_assert!(name.chars().count() <= 9, "doctor row name is too wide");
        Self {
            status,
            name,
            detail: detail.into(),
        }
    }
}

#[derive(Default)]
struct Counts {
    pass: usize,
    warn: usize,
    fail: usize,
    skip: usize,
}

impl Counts {
    fn add(&mut self, status: CheckStatus) {
        match status {
            CheckStatus::Pass => self.pass += 1,
            CheckStatus::Warn => self.warn += 1,
            CheckStatus::Fail => self.fail += 1,
            CheckStatus::Skip => self.skip += 1,
        }
    }

    fn summary(&self) -> String {
        let mut parts = vec![format!("{} pass", self.pass)];
        if self.warn > 0 {
            parts.push(format!("{} warn", self.warn));
        }
        if self.fail > 0 {
            parts.push(format!("{} fail", self.fail));
        }
        if self.skip > 0 {
            parts.push(format!("{} skip", self.skip));
        }
        parts.join(", ")
    }
}

struct ReportRow {
    line: CheckLine,
    suppress_when_pass: bool,
}

impl ReportRow {
    fn visible(line: CheckLine) -> Self {
        Self {
            line,
            suppress_when_pass: false,
        }
    }

    fn advisory(line: CheckLine) -> Self {
        Self {
            line,
            suppress_when_pass: true,
        }
    }

    fn is_visible(&self) -> bool {
        !(self.suppress_when_pass && self.line.status == CheckStatus::Pass)
    }
}

/// Fully probed readiness state. Rendering this value is pure: it performs no
/// environment, filesystem, process, or daemon access.
struct ReadinessReport {
    agents: Vec<ReportRow>,
    patelebot: Vec<ReportRow>,
    projects: Vec<ReportRow>,
    progress: Vec<ReportRow>,
    daemon_healthy: bool,
}

/// Run the full readiness checkup and render it. Returns `(report, any_fail)`;
/// the caller exits 1 iff `any_fail`.
pub fn run_readiness_checkup(paths: &PatelebotPaths) -> (String, bool) {
    let report = gather_readiness(paths);
    let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
    render_readiness(&report, color)
}

fn gather_readiness(paths: &PatelebotPaths) -> ReadinessReport {
    let agents = vec![ReportRow::visible(check_agent(
        "pi",
        patelebot_harness::PI_BIN_ENV,
        "pi",
        true,
        check_vendor_auth_pi,
    ))];

    let daemon_probe = patelebot_core::daemon::probe_daemon(paths);
    let daemon_healthy = daemon_probe.ready;
    let daemon_version = daemon_probe.version;
    let daemon = if daemon_probe.ready {
        CheckLine::new(
            CheckStatus::Pass,
            "daemon",
            daemon_version
                .clone()
                .map(|version| format!("running (v{version})"))
                .unwrap_or_else(|| "running".to_string()),
        )
    } else {
        CheckLine::new(CheckStatus::Warn, "daemon", "not running")
    };
    let version = check_version(paths, daemon_healthy.then_some(daemon_version).flatten());
    let host_skew = check_host_skew(paths);
    let mut patelebot = vec![
        ReportRow::visible(daemon),
        ReportRow::advisory(check_legacy_service()),
        ReportRow::visible(version),
    ];
    if host_skew.is_empty() {
        patelebot.push(ReportRow::advisory(CheckLine::new(
            CheckStatus::Pass,
            "hosts",
            "fleet versions aligned",
        )));
    } else {
        patelebot.extend(host_skew.into_iter().map(ReportRow::visible));
    }
    patelebot.push(ReportRow::visible(check_pricing()));
    patelebot.push(ReportRow::visible(check_home_layout(paths)));
    patelebot.push(ReportRow::advisory(check_legacy_home(paths)));
    patelebot.push(ReportRow::advisory(check_removed_config_fields(paths)));

    ReadinessReport {
        agents,
        patelebot,
        projects: vec![ReportRow::advisory(check_project_skill_faces(paths))],
        progress: check_progress_journals(paths),
        daemon_healthy,
    }
}

fn render_readiness(report: &ReadinessReport, color: bool) -> (String, bool) {
    let mut counts = Counts::default();
    let mut out = String::from("patelebot doctor — readiness checkup\n\n");

    render_section(&mut out, "agents", &report.agents, color, &mut counts);
    render_section(&mut out, "patelebot", &report.patelebot, color, &mut counts);
    render_section(&mut out, "projects", &report.projects, color, &mut counts);
    render_section(&mut out, "progress", &report.progress, color, &mut counts);

    let any_fail = counts.fail > 0;
    out.push_str("summary: ");
    out.push_str(&counts.summary());
    if any_fail {
        out.push_str(" — NOT READY (fix the FAIL lines above)\n");
    } else {
        out.push_str(" — READY (WARN is informational, not blocking)\n");
    }
    if !report.daemon_healthy {
        out.push_str("\ndaemon not running — start it:  patelebot daemon start\n");
    }
    (out, any_fail)
}

fn render_section(
    out: &mut String,
    title: &str,
    rows: &[ReportRow],
    color: bool,
    counts: &mut Counts,
) {
    for row in rows {
        counts.add(row.line.status);
    }
    if !rows.iter().any(ReportRow::is_visible) {
        return;
    }
    out.push_str(title);
    out.push('\n');
    for row in rows.iter().filter(|row| row.is_visible()) {
        let token = status_token(row.line.status, color);
        out.push_str(&format!(
            "  {token} {:<10}{}\n",
            row.line.name, row.line.detail
        ));
    }
    out.push('\n');
}

fn status_token(status: CheckStatus, color: bool) -> String {
    let plain = format!("[{}]", status.label());
    if !color {
        return plain;
    }
    let ansi = match status {
        CheckStatus::Pass => "32",
        CheckStatus::Warn => "33",
        CheckStatus::Fail => "31",
        CheckStatus::Skip => "2",
    };
    format!("\x1b[{ansi}m{plain}\x1b[0m")
}

struct BinaryCheck {
    installed: bool,
    status: CheckStatus,
    detail: String,
}

struct AuthCheck {
    ok: Option<bool>,
    login_hint: &'static str,
    /// Overrides the generic "auth ok" detail text when `ok == Some(true)`,
    /// for vendors whose Pass sources must read differently rather than as a
    /// flat "auth ok".
    ok_detail: Option<&'static str>,
}

impl AuthCheck {
    const fn simple(ok: Option<bool>, login_hint: &'static str) -> Self {
        Self {
            ok,
            login_hint,
            ok_detail: None,
        }
    }
}

struct McpCheck {
    status: CheckStatus,
    detail: String,
}

fn check_agent(
    name: &'static str,
    env_var: &str,
    default_bin: &str,
    required: bool,
    auth_check: fn() -> AuthCheck,
) -> CheckLine {
    let binary = probe_binary(env_var, default_bin, required);
    if !binary.installed {
        return CheckLine::new(binary.status, name, binary.detail);
    }

    let auth = auth_check();
    let mcp = check_vendor_mcp(name);
    let mut status = binary.status.worst(mcp.status);
    let mut details = vec![binary.detail];
    match auth.ok {
        Some(true) => details.push(auth.ok_detail.unwrap_or("auth ok").to_string()),
        Some(false) => {
            status = status.worst(CheckStatus::Warn);
            details.push(format!("auth missing — {}", auth.login_hint));
        }
        None => {}
    }
    details.push(mcp.detail);
    CheckLine::new(status, name, details.join(" · "))
}

/// Shared `<bin> --version` probe. Doctor executes only this read-only version
/// command; daemon-start's registration gate uses a separate no-exec resolver.
fn probe_binary(env_var: &str, default_bin: &str, required: bool) -> BinaryCheck {
    let bin = std::env::var(env_var).unwrap_or_else(|_| default_bin.to_string());
    match Command::new(&bin).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if !stdout.is_empty() {
                stdout
            } else if !stderr.is_empty() {
                stderr
            } else {
                format!("resolved `{bin}`")
            };
            BinaryCheck {
                installed: true,
                status: CheckStatus::Pass,
                detail,
            }
        }
        Ok(out) => {
            let reason = out
                .status
                .code()
                .map(|code| format!("exit {code}"))
                .unwrap_or_else(|| "terminated by signal".to_string());
            BinaryCheck {
                installed: false,
                status: if required {
                    CheckStatus::Fail
                } else {
                    CheckStatus::Warn
                },
                detail: format!(
                    "`{bin} --version` failed ({reason}) — reinstall or point {env_var} at a working binary"
                ),
            }
        }
        Err(_) => {
            let detail = if required {
                format!("not installed — install the {default_bin} CLI or point {env_var} at it")
            } else {
                format!("not installed (optional) — install it or point {env_var} at it")
            };
            BinaryCheck {
                installed: false,
                status: if required {
                    CheckStatus::Fail
                } else {
                    CheckStatus::Warn
                },
                detail,
            }
        }
    }
}

fn check_vendor_auth_pi() -> AuthCheck {
    // Pi may use any configured provider. The RPC feature handshake is the
    // authoritative model/auth verdict when a managed session starts.
    AuthCheck::simple(None, "")
}

fn check_vendor_mcp(vendor: &str) -> McpCheck {
    // This fork drives pi only, and pi's tools arrive through the managed
    // session bridge — there is no per-vendor MCP config file to probe.
    let _ = vendor;
    McpCheck {
        status: CheckStatus::Pass,
        detail: AgentProbeSpec::by_vendor(vendor)
            .and_then(AgentProbeSpec::tool_surface_notice)
            .unwrap_or_else(|| "tools arrive through the managed session bridge".to_string()),
    }
}

/// Residual legacy systemd/launchd unit detection. The clean result is hidden;
/// detected units keep the existing migration text.
fn check_legacy_service() -> CheckLine {
    let paths = crate::legacy_takeover::LegacyServicePaths::from_env();
    match crate::legacy_takeover::detect_legacy_unit(&paths) {
        None => CheckLine::new(
            CheckStatus::Pass,
            "legacy",
            "no legacy service unit",
        ),
        Some((path, true)) => CheckLine::new(
            CheckStatus::Warn,
            "legacy",
            format!(
                "legacy installer-written patelebot unit at {} — systemd/launchd management is retired; migrate with `patelebot daemon start` (auto-takeover: stops + removes the unit, restarts detached)",
                path.display()
            ),
        ),
        Some((path, false)) => CheckLine::new(
            CheckStatus::Warn,
            "legacy",
            format!(
                "service unit at {} was not written by the patelebot installer — patelebot will not manage or delete it; its instance counts as \"not managed\" for `patelebot daemon stop`. Remove it manually if you want patelebot self-management",
                path.display()
            ),
        ),
    }
}

fn check_version(paths: &PatelebotPaths, daemon_version: Option<String>) -> CheckLine {
    let channel = patelebot_core::install_channel::detect(paths);
    let binary_version = env!("CARGO_PKG_VERSION");
    let cache = patelebot_core::version_check::cached_latest(paths).unwrap_or_default();
    let update_available = patelebot_core::version_check::update_available(&cache, binary_version);
    let mut status = CheckStatus::Pass;
    let latest = match update_available {
        Some(latest) => {
            status = CheckStatus::Warn;
            format!("update available → {latest}: run `patelebot update`")
        }
        None if cache.latest_version.is_some() => "up to date".to_string(),
        None => "latest not checked yet".to_string(),
    };
    let mut detail = format!("{binary_version} ({}) · {latest}", channel.as_str());
    if let Some(version) = daemon_version.filter(|version| version != binary_version) {
        status = CheckStatus::Warn;
        detail.push_str(&format!(
            " · daemon runs {version} — restart: `patelebot daemon restart`"
        ));
    }
    CheckLine::new(status, "version", detail)
}

fn check_host_skew(paths: &PatelebotPaths) -> Vec<CheckLine> {
    crate::update::fleet_version_skew(paths, env!("CARGO_PKG_VERSION"))
        .into_iter()
        .map(|detail| CheckLine::new(CheckStatus::Warn, "hosts", detail))
        .collect()
}

/// An age-check only means something when a rate sheet is bundled. This fork
/// drives pi, whose cost is attributed from the session bridge rather than a
/// shipped table, so there is nothing to age. Say that plainly instead of
/// reporting a parse failure that never happened.
fn check_pricing() -> CheckLine {
    CheckLine::new(
        CheckStatus::Skip,
        "pricing",
        "no embedded rate sheet — pi cost is attributed from the session bridge",
    )
}

/// Warn when a legacy `~/.ccteam` home still sits beside the active home.
/// The loader never reads that directory implicitly; the warning points at the
/// explicit migration path so upgrades cannot silently lose settings.
fn check_legacy_home(paths: &PatelebotPaths) -> CheckLine {
    match patelebot_core::detect_legacy_home(&paths.root) {
        Some(legacy) => CheckLine::new(
            CheckStatus::Warn,
            "legacy",
            format!(
                "legacy home detected at {} — migrate with `patelebot doctor --migrate-legacy-home` (or scripts/migrate_ccteam_home.py)",
                legacy.display()
            ),
        ),
        None => CheckLine::new(CheckStatus::Pass, "legacy", "no legacy ~/.ccteam home"),
    }
}

/// Warn when the active config still carries keys for removed vendors or IM
/// channels. Serde ignores unknown fields, so this is how we keep that drop
/// visible instead of silent.
fn check_removed_config_fields(paths: &PatelebotPaths) -> CheckLine {
    let hits = patelebot_core::scan_removed_config_fields(&paths.root);
    if hits.is_empty() {
        return CheckLine::new(
            CheckStatus::Pass,
            "config",
            "no removed vendor/channel fields",
        );
    }
    let listed: Vec<String> = hits
        .iter()
        .take(5)
        .map(|h| format!("{}:{}", h.file, h.key_path))
        .collect();
    let more = if hits.len() > listed.len() {
        format!(" (+{} more)", hits.len() - listed.len())
    } else {
        String::new()
    };
    CheckLine::new(
        CheckStatus::Warn,
        "config",
        format!(
            "{} removed vendor/channel field(s) ignored: {}{}",
            hits.len(),
            listed.join(", "),
            more
        ),
    )
}

fn check_home_layout(paths: &PatelebotPaths) -> CheckLine {
    if !paths.root.exists() {
        return CheckLine::new(
            CheckStatus::Skip,
            "home",
            format!(
                "{} does not exist yet (fresh install)",
                paths.root.display()
            ),
        );
    }
    let Ok(entries) = std::fs::read_dir(&paths.root) else {
        return CheckLine::new(
            CheckStatus::Skip,
            "home",
            format!("could not read {}", paths.root.display()),
        );
    };
    let mut unexpected = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !patelebot_core::canonical_home_dirs().contains(&name) {
            unexpected.push(name.to_string());
        }
    }
    if unexpected.is_empty() {
        CheckLine::new(
            CheckStatus::Pass,
            "home",
            format!("{} matches the canonical layout", paths.root.display()),
        )
    } else {
        unexpected.sort();
        CheckLine::new(
            CheckStatus::Warn,
            "home",
            format!(
                "{} unexpected dir(s) under {} (orchestrator-era leftovers, safe to `rm -rf`): {}",
                unexpected.len(),
                paths.root.display(),
                unexpected.join(", ")
            ),
        )
    }
}

/// Advisory-only scan for registered projects that still use a real legacy
/// `.claude/skills` directory. A clean result is counted but hidden.
fn check_project_skill_faces(paths: &PatelebotPaths) -> CheckLine {
    let config = match patelebot_core::load_patelebot_config(&paths.root) {
        Ok(config) => config,
        Err(err) => {
            return CheckLine::new(
                CheckStatus::Skip,
                "skills",
                format!("could not read registered projects: {err}"),
            );
        }
    };
    let mut legacy = Vec::new();
    for project in config.projects {
        let face = project.path.join(".claude/skills");
        if matches!(
            std::fs::symlink_metadata(&face),
            Ok(metadata) if metadata.file_type().is_dir()
        ) {
            legacy.push(project.slug);
        }
    }
    if legacy.is_empty() {
        CheckLine::new(CheckStatus::Pass, "skills", "no legacy project skill dirs")
    } else {
        legacy.sort();
        CheckLine::new(
            CheckStatus::Warn,
            "skills",
            format!(
                "legacy .claude/skills dir in: {} — migrate: `patelebot skill migrate-project --project <slug>`",
                legacy.join(", ")
            ),
        )
    }
}

#[derive(Default)]
struct ProgressFileScan {
    size: u64,
    corrupt_count: usize,
    first_corrupt_offset: Option<u64>,
    kind_bytes: BTreeMap<String, u64>,
}

fn check_progress_journals(paths: &PatelebotPaths) -> Vec<ReportRow> {
    let slugs = progress_slugs(paths);
    if slugs.is_empty() {
        return vec![ReportRow::advisory(CheckLine::new(
            CheckStatus::Pass,
            "progress",
            "no progress journals yet",
        ))];
    }
    slugs
        .into_iter()
        .map(|slug| ReportRow::visible(check_progress_journal(paths, &slug)))
        .collect()
}

fn check_progress_journal(paths: &PatelebotPaths, slug: &str) -> CheckLine {
    let active = paths.progress_jsonl(slug);
    let archive = progress_bridge::progress_archive_path(&active);
    let mut status = CheckStatus::Pass;
    let mut details = Vec::new();
    let threshold = progress_bridge::progress_rotate_bytes();
    let warning_size = threshold.saturating_mul(4) / 5;

    let active_scan = match scan_progress_file(&active) {
        Ok(scan) => scan,
        Err(error) => {
            status = CheckStatus::Warn;
            details.push(format!("active scan error: {error}"));
            ProgressFileScan::default()
        }
    };
    if active_scan.size > warning_size {
        status = CheckStatus::Warn;
        details.push(format!(
            "active={}B SIZE WARNING (>{}B, 80% of {}B rotation threshold)",
            active_scan.size, warning_size, threshold
        ));
    } else {
        details.push(format!(
            "active={}B (warn >{}B; rotate >{}B)",
            active_scan.size, warning_size, threshold
        ));
    }
    if active_scan.corrupt_count > 0 {
        status = CheckStatus::Warn;
    }
    details.push(format!(
        "active corrupt={} first_offset={}",
        active_scan.corrupt_count,
        format_optional_offset(active_scan.first_corrupt_offset)
    ));

    let archive_scan = match scan_progress_file(&archive) {
        Ok(scan) => scan,
        Err(error) => {
            status = CheckStatus::Warn;
            details.push(format!("archive scan error: {error}"));
            ProgressFileScan::default()
        }
    };
    if archive_scan.corrupt_count > 0 {
        status = CheckStatus::Warn;
    }
    if archive_scan.size > 0 || archive.exists() {
        details.push(format!(
            "archive={}B corrupt={} first_offset={}",
            archive_scan.size,
            archive_scan.corrupt_count,
            format_optional_offset(archive_scan.first_corrupt_offset)
        ));
    }

    let mut histogram = active_scan.kind_bytes;
    for (kind, bytes) in archive_scan.kind_bytes {
        *histogram.entry(kind).or_insert(0) += bytes;
    }
    details.push(format!(
        "TOP KINDS BY BYTES: {}",
        render_top_kinds(histogram)
    ));

    let archive_coverage = match progress_bridge::progress_archive_coverage(&active) {
        Ok(coverage) => coverage,
        Err(error) => {
            status = CheckStatus::Warn;
            details.push(format!("archive marker error: {error}"));
            None
        }
    };
    match progress_bridge::read_progress_checkpoint(&active) {
        Ok(Some(checkpoint)) => {
            if progress_bridge::checkpoint_covers_archive(&checkpoint, archive_coverage.as_ref()) {
                details.push(format!(
                    "checkpoint=consistent seq={} events={}",
                    checkpoint.rotation_sequence, checkpoint.event_count
                ));
                details.push(if archive_coverage.is_some() {
                    "archive status=covered".to_string()
                } else {
                    "archive status=absent".to_string()
                });
            } else {
                status = CheckStatus::Warn;
                details.push(format!(
                    "checkpoint=INCONSISTENT seq={} (coverage marker does not match .1)",
                    checkpoint.rotation_sequence
                ));
                details.push(if archive_coverage.is_some() {
                    "archive status=ORPHAN/uncovered".to_string()
                } else {
                    "archive status=missing but checkpoint still marks coverage".to_string()
                });
            }
        }
        Ok(None) => {
            details.push("checkpoint=absent".to_string());
            if archive_coverage.is_some() {
                status = CheckStatus::Warn;
                details.push("archive status=ORPHAN/uncovered".to_string());
            } else {
                details.push("archive status=absent".to_string());
            }
        }
        Err(error) => {
            status = CheckStatus::Warn;
            details.push(format!("checkpoint=PARSE ERROR ({error})"));
            details.push(if archive_coverage.is_some() {
                "archive status=ORPHAN/coverage unknown".to_string()
            } else {
                "archive status=absent".to_string()
            });
        }
    }

    CheckLine::new(
        status,
        "progress",
        format!("{slug}: {}", details.join(" · ")),
    )
}

fn scan_progress_file(path: &Path) -> Result<ProgressFileScan> {
    let size = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
    };
    let mut kind_bytes = BTreeMap::new();
    let summary = journal::scan_stream_detailed(path, |event, bytes| {
        let kind = event
            .get("event")
            .and_then(serde_json::Value::as_str)
            .or_else(|| event.get("kind").and_then(serde_json::Value::as_str))
            .unwrap_or("<unknown>");
        *kind_bytes.entry(kind.to_string()).or_insert(0_u64) += bytes;
    })?;
    Ok(ProgressFileScan {
        size,
        corrupt_count: summary.corrupt_count,
        first_corrupt_offset: summary.first_corrupt_offset,
        kind_bytes,
    })
}

fn render_top_kinds(histogram: BTreeMap<String, u64>) -> String {
    let mut values = histogram.into_iter().collect::<Vec<_>>();
    values.sort_unstable_by(|(left_kind, left_bytes), (right_kind, right_bytes)| {
        right_bytes
            .cmp(left_bytes)
            .then_with(|| left_kind.cmp(right_kind))
    });
    if values.is_empty() {
        return "none".to_string();
    }
    values
        .into_iter()
        .take(5)
        .map(|(kind, bytes)| format!("{kind}={bytes}B"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_optional_offset(offset: Option<u64>) -> String {
    offset.map_or_else(|| "none".to_string(), |offset| offset.to_string())
}

fn progress_slugs(paths: &PatelebotPaths) -> BTreeSet<String> {
    let mut slugs = patelebot_core::load_patelebot_config(&paths.root)
        .map(|config| {
            config
                .projects
                .into_iter()
                .map(|project| project.slug)
                .collect::<BTreeSet<_>>()
        })
        .unwrap_or_default();
    let Ok(entries) = std::fs::read_dir(paths.progress_dir()) else {
        return slugs;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let slug = name
            .strip_suffix(".checkpoint.json")
            .or_else(|| name.strip_suffix(".1.jsonl"))
            .or_else(|| name.strip_suffix(".jsonl"));
        if let Some(slug) = slug.filter(|slug| !slug.is_empty()) {
            slugs.insert(slug.to_string());
        }
    }
    slugs
}

/// Repair every corrupt active/archive progress journal under this home.
pub fn repair_progress(paths: &PatelebotPaths) -> Result<String> {
    let mut out = String::from("progress repair\n");
    let mut repaired = 0_u64;
    for slug in progress_slugs(paths) {
        let active = paths.progress_jsonl(&slug);
        let targets = [
            active.clone(),
            progress_bridge::progress_archive_path(&active),
        ];
        for target in targets {
            if let Some(report) = progress_bridge::repair_progress_journal(&active, &target)? {
                repaired = repaired.saturating_add(1);
                out.push_str(&format!(
                    "  {slug} {}: kept {}, dropped {}, backup {}\n",
                    target
                        .file_name()
                        .map(|name| name.to_string_lossy())
                        .unwrap_or_default(),
                    report.kept_count,
                    report.dropped_count,
                    report.backup_path.display()
                ));
            }
        }
    }
    if repaired == 0 {
        out.push_str("  no corrupt progress lines found; no journals changed\n");
    } else {
        out.push_str(
            "  note: a torn line usually costs 2 records (the truncated record and the next record glued to it)\n",
        );
    }
    out.push('\n');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_with_daemon(daemon_healthy: bool) -> ReadinessReport {
        ReadinessReport {
            agents: vec![ReportRow::visible(CheckLine::new(
                CheckStatus::Pass,
                "pi",
                "test",
            ))],
            patelebot: vec![ReportRow::visible(CheckLine::new(
                if daemon_healthy {
                    CheckStatus::Pass
                } else {
                    CheckStatus::Warn
                },
                "daemon",
                if daemon_healthy {
                    "running"
                } else {
                    "not running"
                },
            ))],
            projects: Vec::new(),
            progress: Vec::new(),
            daemon_healthy,
        }
    }

    #[test]
    fn renderer_healthy_daemon_ends_on_summary_without_start_hint() {
        let (output, any_fail) = render_readiness(&report_with_daemon(true), false);
        assert!(!any_fail);
        assert!(!output.contains("daemon not running — start it"));
        assert!(output
            .lines()
            .rfind(|line| !line.is_empty())
            .is_some_and(|line| line.starts_with("summary:")));
    }

    #[test]
    fn renderer_unhealthy_daemon_ends_on_start_hint() {
        let (output, any_fail) = render_readiness(&report_with_daemon(false), false);
        assert!(!any_fail);
        assert_eq!(
            output.lines().rfind(|line| !line.is_empty()),
            Some("daemon not running — start it:  patelebot daemon start")
        );
    }

    #[test]
    fn renderer_counts_a_suppressed_clean_advisory() {
        let report = ReadinessReport {
            agents: Vec::new(),
            patelebot: vec![ReportRow::advisory(CheckLine::new(
                CheckStatus::Pass,
                "legacy",
                "clean but hidden",
            ))],
            projects: Vec::new(),
            progress: Vec::new(),
            daemon_healthy: true,
        };
        let (output, any_fail) = render_readiness(&report, false);
        assert!(!any_fail);
        assert!(output.contains("summary: 1 pass — READY"));
        assert!(!output.contains("clean but hidden"));
    }
}
