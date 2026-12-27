// Friendly cron builder for the Schedule-task page (HomeView in schedule mode).
//
// Covers the 90% case with a stackable calendar-style picker:
//   - 每天 at HH:MM          → `M H * * *`
//   - 每周 (pick weekdays)   → `M H * * 1,3,5`
//   - 每月 (pick month days) → `M H 1,15 * *`
// plus a "Custom" mode exposing the raw standard 5-field cron expression for
// anything else. The chosen expression is validated server-side with a
// debounced preview of the next runs in the daemon's local timezone.

import { useEffect, useMemo, useRef, useState } from "react";
import { CalendarDays, Clock, Repeat } from "lucide-react";
import { Input } from "./ui";
import { makeT, type Lang } from "../lib/i18n";
import { previewCron, type CronPreview } from "../lib/sessionsApi";

export type ScheduleFrequency = "daily" | "weekly" | "monthly" | "custom";
export type ScheduleErrorKind = "days" | "empty" | null;

/** Pure cron expression builder for the friendly schedule picker. */
// eslint-disable-next-line react-refresh/only-export-components -- pure helper co-located for vitest.
export function buildCronExpression(input: {
  frequency: ScheduleFrequency;
  hour: number;
  minute: number;
  weekdays: Iterable<number>;
  monthDays: Iterable<number>;
  customCron: string;
}): { cron: string; error: ScheduleErrorKind } {
  const { frequency, hour, minute, customCron } = input;
  if (frequency === "daily") return { cron: `${minute} ${hour} * * *`, error: null };
  if (frequency === "weekly") {
    const list = Array.from(new Set(input.weekdays)).sort((a, b) => a - b);
    if (list.length === 0) return { cron: `${minute} ${hour} * * *`, error: "days" };
    return { cron: `${minute} ${hour} * * ${list.join(",")}`, error: null };
  }
  if (frequency === "monthly") {
    const list = Array.from(new Set(input.monthDays)).sort((a, b) => a - b);
    if (list.length === 0) return { cron: `${minute} ${hour} * * *`, error: "days" };
    return { cron: `${minute} ${hour} ${list.join(",")} * *`, error: null };
  }
  const trimmed = customCron.trim();
  if (!trimmed) return { cron: customCron, error: "empty" };
  return { cron: trimmed, error: null };
}

const WEEKDAY_CHIPS: { value: number; key: string }[] = [
  { value: 1, key: "scheduleWeekdayMon" },
  { value: 2, key: "scheduleWeekdayTue" },
  { value: 3, key: "scheduleWeekdayWed" },
  { value: 4, key: "scheduleWeekdayThu" },
  { value: 5, key: "scheduleWeekdayFri" },
  { value: 6, key: "scheduleWeekdaySat" },
  { value: 0, key: "scheduleWeekdaySun" },
];

const CALENDAR_HEADERS: { value: number; key: string }[] = [
  { value: 0, key: "scheduleWeekdayShortSun" },
  { value: 1, key: "scheduleWeekdayShortMon" },
  { value: 2, key: "scheduleWeekdayShortTue" },
  { value: 3, key: "scheduleWeekdayShortWed" },
  { value: 4, key: "scheduleWeekdayShortThu" },
  { value: 5, key: "scheduleWeekdayShortFri" },
  { value: 6, key: "scheduleWeekdayShortSat" },
];

const HOURS = Array.from({ length: 24 }, (_, i) => i);
const MINUTES = Array.from({ length: 60 }, (_, i) => i);
const MONTH_DAYS = Array.from({ length: 31 }, (_, i) => i + 1);

const pad2 = (value: number) => String(value).padStart(2, "0");

/** Best-effort reverse mapping of an existing cron expression into the
 *  friendly picker state; anything non-trivial falls back to Custom mode. */
function initialStateFromCron(cron: string | undefined): {
  frequency: ScheduleFrequency;
  hour: number;
  minute: number;
  weekdays: ReadonlySet<number>;
  monthDays: ReadonlySet<number>;
  customCron: string;
} {
  const raw = (cron ?? "").trim();
  const fallback = {
    frequency: "daily" as ScheduleFrequency,
    hour: 9,
    minute: 0,
    weekdays: new Set([1]),
    monthDays: new Set([1]),
    customCron: raw || "0 9 * * *",
  };
  const parts = raw.split(/\s+/);
  if (parts.length !== 5) return fallback;
  const [min, hr, dom, mon, dow] = parts;
  if (!min || !hr || !dom || !mon || !dow) return fallback;
  if (mon !== "*" || !/^\d+$/.test(min) || !/^\d+$/.test(hr)) return fallback;
  const minute = Number(min);
  const hour = Number(hr);
  if (minute < 0 || minute > 59 || hour < 0 || hour > 23) return fallback;
  const parseList = (text: string, minVal: number, maxVal: number, normalize7 = false): number[] | null => {
    if (!/^\d+(,\d+)*$/.test(text)) return null;
    const out = text.split(",").map(Number).map((v) => (normalize7 && v === 7 ? 0 : v));
    return out.every((v) => v >= minVal && v <= maxVal) ? out : null;
  };
  if (dom === "*" && dow === "*") {
    return { frequency: "daily", hour, minute, weekdays: new Set([1]), monthDays: new Set([1]), customCron: raw };
  }
  if (dom === "*" && dow !== "*") {
    const list = parseList(dow, 0, 7, true);
    if (list) {
      return { frequency: "weekly", hour, minute, weekdays: new Set(list), monthDays: new Set([1]), customCron: raw };
    }
  }
  if (dow === "*" && dom !== "*") {
    const list = parseList(dom, 1, 31);
    if (list) {
      return { frequency: "monthly", hour, minute, weekdays: new Set([1]), monthDays: new Set(list), customCron: raw };
    }
  }
  return { ...fallback, frequency: "custom", customCron: raw };
}

export default function ScheduleBuilder({
  lang,
  onChange,
  initialCron,
  disabled = false,
}: {
  lang: Lang;
  onChange: (cron: string, error: string | null) => void;
  /** Prefill from an existing cron expression (edit mode). Omit for the
   *  default Daily 09:00. */
  initialCron?: string;
  /** Read-only presentation (Schedule-task view mode). */
  disabled?: boolean;
}) {
  const t = makeT(lang);
  const initial = useState(() => initialStateFromCron(initialCron))[0];
  const [frequency, setFrequency] = useState<ScheduleFrequency>(initial.frequency);
  const [hour, setHour] = useState(initial.hour);
  const [minute, setMinute] = useState(initial.minute);
  const [weekdays, setWeekdays] = useState<ReadonlySet<number>>(initial.weekdays);
  const [monthDays, setMonthDays] = useState<ReadonlySet<number>>(initial.monthDays);
  const [customCron, setCustomCron] = useState(initial.customCron);
  const [preview, setPreview] = useState<CronPreview | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const seqRef = useRef(0);

  const structural = useMemo(() => {
    const built = buildCronExpression({
      frequency,
      hour,
      minute,
      weekdays,
      monthDays,
      customCron,
    });
    const error =
      built.error === "days"
        ? t("scheduleDaysRequired")
        : built.error === "empty"
          ? t("scheduleCronInvalid")
          : null;
    return { cron: built.cron, error };
  }, [frequency, hour, minute, weekdays, monthDays, customCron, t]);

  const cron = structural.cron;

  // Debounced server-side validation + next-run preview.
  useEffect(() => {
    if (structural.error) {
      const seq = ++seqRef.current;
      void seq;
      queueMicrotask(() => {
        setPreviewing(false);
        setPreview(null);
        setPreviewError(structural.error);
      });
      return;
    }
    const seq = ++seqRef.current;
    queueMicrotask(() => setPreviewing(true));
    const timer = setTimeout(() => {
      previewCron(cron)
        .then((result) => {
          if (seq !== seqRef.current) return;
          setPreview(result);
          setPreviewError(null);
        })
        .catch((error: unknown) => {
          if (seq !== seqRef.current) return;
          setPreview(null);
          setPreviewError(error instanceof Error ? error.message : String(error));
        })
        .finally(() => {
          if (seq === seqRef.current) setPreviewing(false);
        });
    }, 260);
    return () => clearTimeout(timer);
  }, [cron, structural.error]);

  const effectiveError = structural.error ?? previewError;
  useEffect(() => {
    onChange(cron, effectiveError);
  }, [cron, effectiveError, onChange]);

  const toggleWeekday = (value: number) => {
    setWeekdays((current) => {
      const next = new Set(current);
      if (next.has(value)) next.delete(value);
      else next.add(value);
      return next;
    });
  };

  const toggleMonthDay = (value: number) => {
    setMonthDays((current) => {
      const next = new Set(current);
      if (next.has(value)) next.delete(value);
      else next.add(value);
      return next;
    });
  };

  // Calendar alignment: first weekday of the current month.
  const now = new Date();
  const firstOffset = new Date(now.getFullYear(), now.getMonth(), 1).getDay();

  const modes: { id: ScheduleFrequency; label: string; testId: string }[] = [
    { id: "daily", label: t("scheduleRepeatDaily"), testId: "cron-mode-daily" },
    { id: "weekly", label: t("scheduleRepeatWeekly"), testId: "cron-mode-weekly" },
    { id: "monthly", label: t("scheduleRepeatMonthly"), testId: "cron-mode-monthly" },
    { id: "custom", label: t("scheduleRepeatCustom"), testId: "cron-mode-custom" },
  ];

  const formatNext = (iso: string) => {
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) return iso;
    return date.toLocaleString(lang === "en" ? "en-US" : "zh-CN", {
      month: "2-digit",
      day: "2-digit",
      hour: "2-digit",
      minute: "2-digit",
      hour12: false,
    });
  };

  return (
    <div
      className={`cron-builder${disabled ? " disabled" : ""}`}
      data-testid="cron-builder"
      aria-disabled={disabled}
    >
      <div className="cron-modes" role="tablist" aria-label={t("scheduleCron")}>
        {modes.map((mode) => (
          <button
            key={mode.id}
            type="button"
            role="tab"
            aria-selected={frequency === mode.id}
            data-testid={mode.testId}
            disabled={disabled}
            className={`cron-mode ${frequency === mode.id ? "active" : ""}`}
            onClick={() => setFrequency(mode.id)}
          >
            <Repeat className="size-3" aria-hidden />
            {mode.label}
          </button>
        ))}
      </div>

      {frequency === "custom" ? (
        <div className="cron-row">
          <Clock className="size-3.5" aria-hidden />
          <Input
            className="cron-custom-input font-mono text-xs"
            data-testid="cron-custom-input"
            disabled={disabled}
            value={customCron}
            spellCheck={false}
            autoComplete="off"
            aria-label={t("scheduleCron")}
            placeholder="0 9 * * *"
            onChange={(e) => setCustomCron(e.currentTarget.value)}
          />
          <span className="cron-hint">{t("scheduleCustomCronHint")}</span>
        </div>
      ) : (
        <div className="cron-row">
          <span className="cron-label">
            <Clock className="size-3.5" aria-hidden />
            {t("scheduleAt")}
          </span>
          <select
            className="cron-select"
            data-testid="cron-hour"
            aria-label={t("scheduleCronHour")}
            disabled={disabled}
            value={hour}
            onChange={(e) => setHour(Number(e.currentTarget.value))}
          >
            {HOURS.map((h) => (
              <option key={h} value={h}>
                {pad2(h)}
              </option>
            ))}
          </select>
          <span className="cron-colon">:</span>
          <select
            className="cron-select"
            data-testid="cron-minute"
            aria-label={t("scheduleCronMinute")}
            value={minute}
            onChange={(e) => setMinute(Number(e.currentTarget.value))}
          >
            {MINUTES.map((m) => (
              <option key={m} value={m}>
                {pad2(m)}
              </option>
            ))}
          </select>
        </div>
      )}

      {frequency === "weekly" ? (
        <div className="cron-row cron-weekdays" data-testid="cron-weekdays" aria-label={t("scheduleSelectWeekdays")}>
          {WEEKDAY_CHIPS.map((day) => (
            <button
              key={day.value}
              type="button"
              className={`cron-day-chip ${weekdays.has(day.value) ? "selected" : ""}`}
              data-testid={`cron-weekday-${day.value}`}
              disabled={disabled}
              aria-pressed={weekdays.has(day.value)}
              onClick={() => toggleWeekday(day.value)}
            >
              {t(day.key)}
            </button>
          ))}
        </div>
      ) : null}

      {frequency === "monthly" ? (
        <div className="cron-calendar" data-testid="cron-month-days" aria-label={t("scheduleSelectMonthDays")}>
          <div className="cron-cal-head">
            <CalendarDays className="size-3.5" aria-hidden />
            {t("scheduleSelectMonthDays")}
          </div>
          <div className="cron-cal-week">
            {CALENDAR_HEADERS.map((day) => (
              <span key={day.value}>{t(day.key)}</span>
            ))}
          </div>
          <div className="cron-cal-grid">
            {Array.from({ length: firstOffset }, (_, i) => (
              <span key={`pad-${i}`} aria-hidden />
            ))}
            {MONTH_DAYS.map((day) => (
              <button
                key={day}
                type="button"
                className={`cron-cal-day ${monthDays.has(day) ? "selected" : ""}`}
                data-testid={`cron-day-${day}`}
                disabled={disabled}
                aria-pressed={monthDays.has(day)}
                onClick={() => toggleMonthDay(day)}
              >
                {day}
              </button>
            ))}
          </div>
        </div>
      ) : null}

      <div className="cron-preview" data-testid="cron-preview">
        <code className="cron-expr" data-testid="cron-expression" title={t("scheduleCron")}>
          {cron}
        </code>
        {effectiveError ? (
          <span className="cron-error" role="alert" data-testid="cron-error">
            {effectiveError}
          </span>
        ) : preview ? (
          <span className="cron-next" data-testid="cron-next">
            {t("scheduleNextRuns")}: {preview.next.map(formatNext).join("  ·  ")}
          </span>
        ) : previewing ? (
          <span className="cron-checking">{t("scheduleGenerating")}</span>
        ) : null}
        {preview && !effectiveError ? (
          <span className="cron-tz" title={t("scheduleCronTimezone")}>
            {preview.timezone}
          </span>
        ) : null}
      </div>
    </div>
  );
}
