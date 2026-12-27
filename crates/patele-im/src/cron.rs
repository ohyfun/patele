//! Standard 5-field cron scheduling + durable per-session cron tasks.
//!
//! The expression grammar is the industry-standard crontab form:
//!
//! ```text
//! ┌───────────── minute       (0 - 59)
//! │ ┌─────────── hour         (0 - 23)
//! │ │ ┌───────── day of month (1 - 31)
//! │ │ │ ┌─────── month        (1 - 12, JAN-DEC)
//! │ │ │ │ ┌───── day of week  (0 - 7, 0/7 = Sunday, SUN-SAT)
//! │ │ │ │ │
//! * * * * *
//! ```
//!
//! Fields accept `*`, lists (`1,15`), ranges (`1-5`), steps (`*/15`, `0-30/5`)
//! and the common macros (`@hourly`, `@daily`, `@weekly`, `@monthly`,
//! `@yearly`). `?` is accepted as `*` for day-of-month / day-of-week, and the
//! classic Vixie rule applies: when BOTH day fields are restricted, a day
//! matches if either matches; otherwise both must match.
//!
//! Evaluation uses the daemon's local timezone. Like `scheduled.rs`, this
//! module holds parsing/persistence only; the gateway owns ACLs, the scheduler
//! wake-up timer, and dispatching due runs through the ordinary user-turn path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// Per-session cron-task cap.
pub const MAX_CRON_PER_SID: usize = 50;
/// How far ahead `next_after` searches (covers leap-year Feb 29).
const SEARCH_DAYS: usize = 366 * 8;

/// Spawn configuration captured when a cron task targets a brand-new session.
/// The session itself is created lazily at the first due run, so the user
/// never sees an empty session sitting in the sidebar before then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CronSpawnSpec {
    /// Wire token of the vendor (`pi-bolt` / `pi`).
    #[serde(default)]
    pub vendor: String,
    /// Explicit model id picked in the composer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Explicit reasoning-effort token picked in the composer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// One durable recurring task bound to a session (or lazily to a new session
/// when `sid` is empty).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronTask {
    /// Daemon-wide monotonic short id (`t{n}`).
    pub id: String,
    /// Target gateway session; empty means "create a new session in `project`
    /// at the first due run" (`spawn` holds its spawn config).
    pub sid: String,
    /// Catalog project slug owning the session.
    pub project: String,
    /// Normal-user-turn body sent on every run.
    pub text: String,
    /// Original 5-field expression (or `@macro`).
    pub cron: String,
    /// Whether the task fires on schedule (toggle off to pause without losing it).
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// UTC creation time.
    pub created_at: DateTime<Utc>,
    /// Owner identity that created the task.
    #[serde(default)]
    pub created_by: Option<String>,
    /// UTC time of the last fired occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
    /// Last dispatch failure (kept on the task; cleared by a successful run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Original human delivery channel (IM-origin tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_channel: Option<String>,
    /// Original human chat id (IM-origin tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_chat_id: Option<String>,
    /// Spawn config for a deferred new-session task (`sid` empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<CronSpawnSpec>,
}

fn default_enabled() -> bool {
    true
}

impl CronTask {
    /// Next fire time strictly after `after` (UTC).
    pub fn next_run_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let schedule = parse_cron(&self.cron).ok()?;
        schedule.next_after_utc(after)
    }

    /// The fire time owed right now, based on the last run (or creation).
    pub fn due_at(&self) -> Option<DateTime<Utc>> {
        if !self.enabled {
            return None;
        }
        self.next_run_after(self.last_run_at.unwrap_or(self.created_at))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct CronFile {
    #[serde(default)]
    tasks: Vec<CronTask>,
}

/// `<project>/.patele/chat/<sid>/cron.json`.
pub fn cron_path(project_dir: &Path, sid: &str) -> PathBuf {
    project_dir
        .join(".patele")
        .join("chat")
        .join(sid)
        .join("cron.json")
}

/// Read one session's cron tasks. A missing file is an empty list.
pub fn read_cron(project_dir: &Path, sid: &str) -> Result<Vec<CronTask>> {
    let path = cron_path(project_dir, sid);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let file: CronFile =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(file.tasks)
}

/// Atomically replace one session's cron tasks.
pub fn write_cron(project_dir: &Path, sid: &str, tasks: &[CronTask]) -> Result<()> {
    let path = cron_path(project_dir, sid);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(&CronFile {
        tasks: tasks.to_vec(),
    })?;
    patele_harness::atomic_write_durable(&path, &bytes)
}

/// `<project>/.patele/cron-pending.json` — tasks waiting for a first run to
/// lazily create their session.
pub fn cron_pending_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".patele").join("cron-pending.json")
}

/// Read one project's pending (deferred new-session) cron tasks.
pub fn read_pending_cron(project_dir: &Path) -> Result<Vec<CronTask>> {
    let path = cron_pending_path(project_dir);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let file: CronFile =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(file.tasks)
}

/// Atomically replace one project's pending cron tasks.
pub fn write_pending_cron(project_dir: &Path, tasks: &[CronTask]) -> Result<()> {
    let path = cron_pending_path(project_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(&CronFile {
        tasks: tasks.to_vec(),
    })?;
    patele_harness::atomic_write_durable(&path, &bytes)
}

/// Scan every registered project's session chat directories on daemon start.
pub fn scan_cron(projects: &BTreeMap<String, PathBuf>) -> Vec<(PathBuf, CronTask)> {
    let mut rows = Vec::new();
    for (slug, project_dir) in projects {
        // Deferred new-session tasks live at project level until first run.
        match read_pending_cron(project_dir) {
            Ok(tasks) => rows.extend(tasks.into_iter().map(|mut task| {
                task.sid.clear();
                task.project = slug.clone();
                (project_dir.clone(), task)
            })),
            Err(err) => tracing::warn!(
                project = %slug,
                error = %err,
                "cron queue rebuild skipped corrupt pending file"
            ),
        }
        let chat_dir = project_dir.join(".patele").join("chat");
        let Ok(entries) = std::fs::read_dir(&chat_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let sid = entry.file_name().to_string_lossy().into_owned();
            match read_cron(project_dir, &sid) {
                Ok(tasks) => rows.extend(tasks.into_iter().map(|mut task| {
                    task.sid = sid.clone();
                    task.project = slug.clone();
                    (project_dir.clone(), task)
                })),
                Err(err) => tracing::warn!(
                    project = %slug,
                    sid = %sid,
                    error = %err,
                    "cron queue rebuild skipped corrupt file"
                ),
            }
        }
    }
    rows.sort_by(|a, b| {
        a.1.created_at
            .cmp(&b.1.created_at)
            .then_with(|| a.1.id.cmp(&b.1.id))
    });
    rows
}

// ── cron expression parsing ──────────────────────────────────────────────────

/// A parsed 5-field cron expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronSchedule {
    minutes: BTreeSet<u32>,
    hours: BTreeSet<u32>,
    days_of_month: BTreeSet<u32>,
    months: BTreeSet<u32>,
    days_of_week: BTreeSet<u32>,
    dom_restricted: bool,
    dow_restricted: bool,
    /// Macro-expanded canonical 5-field form (`* * * * *`).
    pub normalized: String,
}

const MONTH_NAMES: &[(&str, u32)] = &[
    ("JAN", 1),
    ("FEB", 2),
    ("MAR", 3),
    ("APR", 4),
    ("MAY", 5),
    ("JUN", 6),
    ("JUL", 7),
    ("AUG", 8),
    ("SEP", 9),
    ("OCT", 10),
    ("NOV", 11),
    ("DEC", 12),
];

const DOW_NAMES: &[(&str, u32)] = &[
    ("SUN", 0),
    ("MON", 1),
    ("TUE", 2),
    ("WED", 3),
    ("THU", 4),
    ("FRI", 5),
    ("SAT", 6),
];

/// Parse a standard 5-field cron expression (or `@macro`).
pub fn parse_cron(input: &str) -> Result<CronSchedule, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("cron 表达式不能为空".to_string());
    }
    let expanded = expand_macro(raw)?;
    let fields: Vec<&str> = expanded.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron 表达式需要 5 个字段（分 时 日 月 周），当前有 {} 个",
            fields.len()
        ));
    }
    let minutes = parse_field(fields[0], 0, 59, None, "分")?;
    let hours = parse_field(fields[1], 0, 23, None, "时")?;
    let days_of_month = parse_field(fields[2], 1, 31, None, "日")?;
    let months = parse_field(fields[3], 1, 12, Some(MONTH_NAMES), "月")?;
    let mut days_of_week = parse_field(fields[4], 0, 7, Some(DOW_NAMES), "周")?;
    // Standard cron treats 7 as Sunday too; fold it onto 0.
    if days_of_week.remove(&7) {
        days_of_week.insert(0);
    }
    let dom_raw = fields[2].trim();
    let dow_raw = fields[4].trim();
    let dom_restricted = dom_raw != "*" && dom_raw != "?";
    let dow_restricted = dow_raw != "*" && dow_raw != "?";
    let normalized = format!(
        "{} {} {} {} {}",
        fields[0].trim(),
        fields[1].trim(),
        fields[2].trim(),
        fields[3].trim(),
        fields[4].trim()
    );
    Ok(CronSchedule {
        minutes,
        hours,
        days_of_month,
        months,
        days_of_week,
        dom_restricted,
        dow_restricted,
        normalized,
    })
}

fn expand_macro(raw: &str) -> Result<String, String> {
    if !raw.starts_with('@') {
        return Ok(raw.to_string());
    }
    let mapped = match raw.to_ascii_lowercase().as_str() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        "@yearly" | "@annually" => "0 0 1 1 *",
        other => return Err(format!("不支持的 cron 宏: {other}")),
    };
    Ok(mapped.to_string())
}

fn parse_field(
    raw: &str,
    min: u32,
    max: u32,
    names: Option<&[(&str, u32)]>,
    label: &str,
) -> Result<BTreeSet<u32>, String> {
    let mut values = BTreeSet::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(format!("{label} 字段包含空项"));
        }
        let (base, step) = match token.split_once('/') {
            Some((base, step_raw)) => {
                let step = step_raw
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|step| *step > 0)
                    .ok_or_else(|| format!("{label} 字段的步长非法: {step_raw}"))?;
                (base.trim(), step)
            }
            None => (token, 1),
        };
        let (start, end) = if base == "*" || base == "?" {
            (min, max)
        } else if let Some((from, to)) = base.split_once('-') {
            let from = parse_value(from, min, max, names, label)?;
            let to = parse_value(to, min, max, names, label)?;
            if from > to {
                return Err(format!("{label} 字段的范围倒置: {base}"));
            }
            (from, to)
        } else {
            let value = parse_value(base, min, max, names, label)?;
            if token.contains('/') {
                // `5/15` means "from 5 to max step 15" (standard cron).
                (value, max)
            } else {
                (value, value)
            }
        };
        let mut value = start;
        while value <= end {
            values.insert(value);
            value = value.saturating_add(step);
        }
    }
    if values.is_empty() {
        return Err(format!("{label} 字段没有有效取值"));
    }
    Ok(values)
}

fn parse_value(
    raw: &str,
    min: u32,
    max: u32,
    names: Option<&[(&str, u32)]>,
    label: &str,
) -> Result<u32, String> {
    let text = raw.trim();
    if let Some(names) = names {
        if let Some((_, value)) = names
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(text))
        {
            if *value < min || *value > max {
                return Err(format!("{label} 字段取值越界: {text}"));
            }
            return Ok(*value);
        }
    }
    let value = text
        .parse::<u32>()
        .map_err(|_| format!("{label} 字段取值非法: {text}"))?;
    if value < min || value > max {
        return Err(format!("{label} 字段需在 {min}-{max} 之间: {text}"));
    }
    Ok(value)
}

impl CronSchedule {
    /// Next fire time strictly after `after` in the daemon's local timezone.
    pub fn next_after(&self, after: DateTime<Local>) -> Option<DateTime<Local>> {
        let start_date = after.date_naive();
        for day_offset in 0..=SEARCH_DAYS {
            let date = start_date.checked_add_signed(Duration::days(day_offset as i64))?;
            if !self.day_matches(date) {
                continue;
            }
            let mut best: Option<DateTime<Local>> = None;
            for &hour in &self.hours {
                for &minute in &self.minutes {
                    let Some(naive) = date.and_hms_opt(hour, minute, 0) else {
                        continue;
                    };
                    let candidate = match Local.from_local_datetime(&naive) {
                        LocalResult::Single(value) => Some(value),
                        LocalResult::Ambiguous(first, second) => Some(first.min(second)),
                        LocalResult::None => None,
                    };
                    let Some(candidate) = candidate else {
                        continue;
                    };
                    if candidate > after && best.is_none_or(|current| candidate < current) {
                        best = Some(candidate);
                    }
                }
            }
            if best.is_some() {
                return best;
            }
        }
        None
    }

    /// [`Self::next_after`] taking/returning UTC instants.
    pub fn next_after_utc(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let local = after.with_timezone(&Local);
        self.next_after(local)
            .map(|value| value.with_timezone(&Utc))
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        if !self.months.contains(&date.month()) {
            return false;
        }
        let dom = self.days_of_month.contains(&date.day());
        let dow = self
            .days_of_week
            .contains(&date.weekday().num_days_from_sunday());
        match (self.dom_restricted, self.dow_restricted) {
            (true, true) => dom || dow,
            (true, false) => dom,
            (false, true) => dow,
            (false, false) => true,
        }
    }
}

/// Next `count` fire times after `after` (UTC), for the UI preview.
pub fn upcoming(
    expression: &str,
    after: DateTime<Utc>,
    count: usize,
) -> Result<Vec<DateTime<Utc>>, String> {
    let schedule = parse_cron(expression)?;
    let mut out = Vec::with_capacity(count);
    let mut cursor = schedule
        .next_after_utc(after)
        .ok_or_else(|| "cron 表达式在可预见范围内没有触发时间".to_string())?;
    for _ in 0..count {
        out.push(cursor);
        let Some(next) = schedule.next_after_utc(cursor) else {
            break;
        };
        cursor = next;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).single().unwrap()
    }

    #[test]
    fn parses_standard_fields_lists_ranges_steps_and_names() {
        let schedule = parse_cron("*/15 9-17 * JAN-MAR 1-5").unwrap();
        assert_eq!(schedule.minutes.len(), 4);
        assert!(schedule.minutes.contains(&0) && schedule.minutes.contains(&45));
        assert_eq!(schedule.hours.len(), 9);
        assert_eq!(schedule.months.len(), 3);
        assert_eq!(schedule.days_of_week.len(), 5);
        // Sunday as 7 folds onto 0.
        let sunday = parse_cron("0 0 * * 7").unwrap();
        assert!(sunday.days_of_week.contains(&0));
        // Invalid fields are rejected with a readable message.
        assert!(parse_cron("* * *").is_err());
        assert!(parse_cron("60 * * * *").is_err());
        assert!(parse_cron("* * * * 8").is_err());
        assert!(parse_cron("*/0 * * * *").is_err());
        assert!(parse_cron("@nope").is_err());
    }

    #[test]
    fn computes_next_fire_times_in_local_time() {
        // Every 15 minutes after 10:07 → 10:15.
        let schedule = parse_cron("*/15 * * * *").unwrap();
        assert_eq!(
            schedule.next_after(local(2026, 12, 27, 10, 7)),
            Some(local(2026, 12, 27, 10, 15))
        );
        // Daily at 09:30 after 10:00 → next day 09:30.
        let daily = parse_cron("30 9 * * *").unwrap();
        assert_eq!(
            daily.next_after(local(2026, 12, 27, 10, 0)),
            Some(local(2026, 12, 28, 9, 30))
        );
        // @hourly at the top of the hour.
        let hourly = parse_cron("@hourly").unwrap();
        assert_eq!(
            hourly.next_after(local(2026, 12, 27, 10, 0)),
            Some(local(2026, 12, 27, 11, 0))
        );
    }

    #[test]
    fn dom_and_dow_are_ored_only_when_both_are_restricted() {
        // 2026-12-27 is a Sunday. `0 0 13 * 1` → Monday OR 13th; next after
        // Sat 2026-12-26 is Sunday? Actually DOM=13/ DOW=Monday: next Mon 28th.
        let either = parse_cron("0 0 13 * 1").unwrap();
        assert_eq!(
            either.next_after(local(2026, 12, 26, 12, 0)),
            Some(local(2026, 12, 28, 0, 0))
        );
        // Only DOM restricted: `0 0 13 * *` ignores weekday (Dec 13 has
        // already passed, so the next run is Jan 13).
        let dom_only = parse_cron("0 0 13 * *").unwrap();
        assert_eq!(
            dom_only.next_after(local(2026, 12, 26, 12, 0)),
            Some(local(2027, 1, 13, 0, 0))
        );
    }

    #[test]
    fn upcoming_returns_requested_number_of_runs() {
        let after = Local
            .with_ymd_and_hms(2026, 12, 27, 9, 0, 0)
            .single()
            .unwrap()
            .with_timezone(&Utc);
        let runs = upcoming("0 9 * * *", after, 3).unwrap();
        assert_eq!(runs.len(), 3);
        assert!(runs[0] < runs[1] && runs[1] < runs[2]);
    }

    #[test]
    fn cron_tasks_round_trip_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let task = CronTask {
            id: "t1".into(),
            sid: "s1".into(),
            project: "demo".into(),
            text: "daily report".into(),
            cron: "0 9 * * *".into(),
            enabled: true,
            created_at: now,
            created_by: Some("user:web-api".into()),
            last_run_at: None,
            last_error: None,
            reply_channel: None,
            reply_chat_id: None,
            spawn: None,
        };
        write_cron(tmp.path(), "s1", std::slice::from_ref(&task)).unwrap();
        let loaded = read_cron(tmp.path(), "s1").unwrap();
        assert_eq!(loaded, vec![task]);
        assert!(read_cron(tmp.path(), "missing").unwrap().is_empty());
        let mut projects = BTreeMap::new();
        projects.insert("demo".to_string(), tmp.path().to_path_buf());
        let scanned = scan_cron(&projects);
        assert_eq!(scanned.len(), 1);
        assert_eq!(scanned[0].1.sid, "s1");
    }
}
