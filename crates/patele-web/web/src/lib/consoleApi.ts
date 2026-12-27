// Settings → 控制台: REST + pure state helpers for the chat-style bash console
// (admin/operator only). The SSE hook lives in `ConsolePanel.tsx`.

export const CONSOLE_MAX_LINES = 10_000;

export type ConsoleStatus = "running" | "done" | "cancelled" | "error";

export interface ConsoleEntry {
  id: string;
  command: string;
  output: string;
  exit_code?: number | null;
  status: ConsoleStatus;
  started_at: string;
  finished_at?: string | null;
}

export interface ConsoleSnapshot {
  entries: ConsoleEntry[];
  running?: string | null;
  user?: string;
  shell?: string;
  max_lines?: number;
}

export type ConsoleEvent =
  | { type: "snapshot"; snapshot: ConsoleSnapshot }
  | { type: "start"; entry: ConsoleEntry }
  | { type: "output"; id: string; chunk: string }
  | { type: "done"; entry: ConsoleEntry }
  | { type: "cleared" };

/** Lines in `text`, counting a trailing unterminated line (`"a\n"`=1, `"a\nb"`=2). */
export function outputLineCount(text: string): number {
  if (!text) return 0;
  let newlines = 0;
  for (let index = 0; index < text.length; index += 1) {
    if (text.charCodeAt(index) === 10) newlines += 1;
  }
  return newlines + (text.endsWith("\n") ? 0 : 1);
}

function tailLines(text: string, keep: number): string {
  if (keep <= 0) return "";
  const total = outputLineCount(text);
  if (total <= keep) return text;
  let drop = total - keep;
  let index = 0;
  while (drop > 0) {
    const next = text.indexOf("\n", index);
    if (next === -1) return "";
    index = next + 1;
    drop -= 1;
  }
  return text.slice(index);
}

/** Running line totals keyed by the entry-array identity this module produced
 *  or was handed. `applyConsoleEvent` returns a fresh array on every change,
 *  so the memo lets a streamed chunk update the total in O(1) instead of
 *  re-scanning 10,000 lines (~MBs) of output on every 40 ms SSE frame. */
const lineTotals = new WeakMap<readonly ConsoleEntry[], number>();

function totalLinesOf(entries: readonly ConsoleEntry[]): number {
  const cached = lineTotals.get(entries);
  if (cached !== undefined) return cached;
  let total = 0;
  for (const entry of entries) total += outputLineCount(entry.output);
  lineTotals.set(entries, total);
  return total;
}

/** How many lines `outputLineCount(prev + appended) - outputLineCount(prev)`. */
function lineDelta(prev: string, appended: string): number {
  if (!appended) return 0;
  let newlines = 0;
  for (let index = 0; index < appended.length; index += 1) {
    if (appended.charCodeAt(index) === 10) newlines += 1;
  }
  const appendedEndsNl = appended.endsWith("\n");
  if (prev === "") return newlines + (appendedEndsNl ? 0 : 1);
  if (!prev.endsWith("\n")) {
    return Math.max(0, newlines + (appendedEndsNl ? 0 : 1) - 1);
  }
  return newlines + (appendedEndsNl ? 0 : 1);
}

/** Mirror of the server's bounded window: keep at most the newest `maxLines`
 *  output lines, dropping the oldest entries first (a single oversized entry
 *  keeps its newest lines). Entries are immutable; an in-cap input is returned
 *  as a shallow array copy (no per-entry object clones). */
export function trimConsoleEntries(
  entries: readonly ConsoleEntry[],
  maxLines: number = CONSOLE_MAX_LINES,
): ConsoleEntry[] {
  if (entries.length === 0) return [];
  let total = totalLinesOf(entries);
  if (total <= maxLines) {
    const copy = entries.slice();
    lineTotals.set(copy, total);
    return copy;
  }
  const next = entries.slice();
  let head = 0;
  const lines: number[] = entries.map((entry) => outputLineCount(entry.output));
  while (total > maxLines && next.length - head > 1) {
    total -= lines[head]!;
    head += 1;
  }
  const kept = head > 0 ? next.slice(head) : next;
  if (total > maxLines && kept.length === 1) {
    const trimmed = tailLines(kept[0]!.output, maxLines);
    kept[0] = { ...kept[0]!, output: trimmed };
    total = outputLineCount(trimmed);
  }
  lineTotals.set(kept, total);
  return kept;
}

/** Index of the LAST entry with `id` (the server appends new entries, and a
 *  persisted history from older daemons could carry a duplicate id). */
function lastIndexById(entries: readonly ConsoleEntry[], id: string): number {
  for (let index = entries.length - 1; index >= 0; index -= 1) {
    if (entries[index]!.id === id) return index;
  }
  return -1;
}

/** Keep the newest occurrence of each id (snapshot from an older daemon could
 *  contain duplicated `c-N` ids from restarts). */
function dedupeEntriesKeepingLatest(entries: ConsoleEntry[]): ConsoleEntry[] {
  const seen = new Set<string>();
  const kept: ConsoleEntry[] = [];
  for (let index = entries.length - 1; index >= 0; index -= 1) {
    const entry = entries[index]!;
    if (seen.has(entry.id)) continue;
    seen.add(entry.id);
    kept.push(entry);
  }
  kept.reverse();
  return kept;
}

/** Fold one console event into the entry list and re-apply the 10,000-line
 *  cap. Pure + unit-testable (mirrors the server's authoritative snapshot). */
export function applyConsoleEvent(
  entries: readonly ConsoleEntry[],
  event: ConsoleEvent,
  maxLines: number = CONSOLE_MAX_LINES,
): ConsoleEntry[] {
  switch (event.type) {
    case "snapshot":
      return trimConsoleEntries(
        dedupeEntriesKeepingLatest(event.snapshot.entries ?? []),
        maxLines,
      );
    case "cleared":
      return [];
    case "start": {
      if (lastIndexById(entries, event.entry.id) >= 0) {
        return trimConsoleEntries(entries, maxLines);
      }
      const next = [...entries, event.entry];
      lineTotals.set(next, totalLinesOf(entries) + outputLineCount(event.entry.output));
      return totalLinesOf(next) <= maxLines ? next : trimConsoleEntries(next, maxLines);
    }
    case "output": {
      const index = lastIndexById(entries, event.id);
      if (index < 0) return entries as ConsoleEntry[];
      const previous = entries[index]!;
      const delta = lineDelta(previous.output, event.chunk);
      const next = entries.slice();
      next[index] = { ...previous, output: previous.output + event.chunk };
      const total = totalLinesOf(entries) + delta;
      lineTotals.set(next, total);
      // Only scan/trim when the incremental total actually crosses the cap.
      return total <= maxLines ? next : trimConsoleEntries(next, maxLines);
    }
    case "done": {
      const index = lastIndexById(entries, event.entry.id);
      if (index < 0) return trimConsoleEntries(entries, maxLines);
      const previous = entries[index]!;
      const delta =
        outputLineCount(event.entry.output) - outputLineCount(previous.output);
      const next = entries.slice();
      next[index] = event.entry;
      const total = totalLinesOf(entries) + delta;
      lineTotals.set(next, total);
      return total <= maxLines ? next : trimConsoleEntries(next, maxLines);
    }
  }
}

function parseConsoleEntryValue(value: unknown): ConsoleEntry | null {
  if (typeof value !== "object" || value === null) return null;
  const entry = value as Partial<ConsoleEntry>;
  if (typeof entry.id !== "string" || typeof entry.command !== "string") {
    return null;
  }
  const statuses: ConsoleStatus[] = ["running", "done", "cancelled", "error"];
  return {
    id: entry.id,
    command: entry.command,
    output: typeof entry.output === "string" ? entry.output : "",
    exit_code: typeof entry.exit_code === "number" ? entry.exit_code : null,
    status: statuses.includes(entry.status as ConsoleStatus)
      ? (entry.status as ConsoleStatus)
      : "done",
    started_at: typeof entry.started_at === "string" ? entry.started_at : "",
    finished_at: typeof entry.finished_at === "string" ? entry.finished_at : null,
  };
}

export function parseConsoleEntry(raw: string): ConsoleEntry | null {
  try {
    return parseConsoleEntryValue(JSON.parse(raw) as unknown);
  } catch {
    return null;
  }
}

export function parseConsoleSnapshot(raw: string): ConsoleSnapshot | null {
  try {
    const parsed = JSON.parse(raw) as unknown;
    if (typeof parsed !== "object" || parsed === null) return null;
    const value = parsed as Partial<ConsoleSnapshot>;
    const entries = Array.isArray(value?.entries)
      ? value.entries
          .map((entry) => parseConsoleEntryValue(entry))
          .filter((entry): entry is ConsoleEntry => entry !== null)
      : [];
    return {
      entries,
      running: typeof value?.running === "string" ? value.running : null,
      user: typeof value?.user === "string" ? value.user : undefined,
      shell: typeof value?.shell === "string" ? value.shell : undefined,
      max_lines: typeof value?.max_lines === "number" ? value.max_lines : CONSOLE_MAX_LINES,
    };
  } catch {
    return null;
  }
}

async function consoleError(res: Response): Promise<string> {
  const fallback = `HTTP ${res.status}`;
  try {
    const type = res.headers.get("content-type") ?? "";
    if (type.includes("application/json")) {
      const body = (await res.json()) as { error?: unknown; message?: unknown };
      const msg = body.error ?? body.message;
      if (typeof msg === "string" && msg.trim()) return msg;
      return fallback;
    }
    const text = (await res.text()).trim();
    return text ? `HTTP ${res.status}: ${text.slice(0, 200)}` : fallback;
  } catch {
    return fallback;
  }
}

async function postConsole<T>(url: string, body: unknown): Promise<T> {
  const res = await fetch(url, {
    method: "POST",
    credentials: "same-origin",
    headers: { Accept: "application/json", "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await consoleError(res));
  return (await res.json()) as T;
}

export function consoleExec(command: string): Promise<{ accepted: boolean; id: string }> {
  return postConsole<{ accepted: boolean; id: string }>("/api/v1/console/exec", { command });
}

export function consoleClear(): Promise<{ cleared: boolean }> {
  return postConsole<{ cleared: boolean }>("/api/v1/console/clear", {});
}

export function consoleInterrupt(): Promise<{ interrupted: boolean }> {
  return postConsole<{ interrupted: boolean }>("/api/v1/console/interrupt", {});
}
