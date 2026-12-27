// v0.8.7 W4 (DD.1) — REST client for the gateway session resource API
// (`/api/v1/...`), the per-session web UI surface.
//
// This is the namespace of the gateway `s{n}` session ids (minted by the
// IM gateway), NOT the legacy workflow ids that `listApi.ts`
// (`/sessions/active`) + the operator pages use. The new
// per-session ChatConsole drives sessions exclusively through these
// endpoints; the legacy SessionsListPage / SessionDetail stay on their own
// (unrepointed) progress.jsonl world.
//
// Auth: every call is a plain same-origin `fetch`; the global
// `fetchInterceptor` monkey-patch attaches `Authorization: Bearer <token>`
// automatically (the SSE hook authenticates via cookie instead — see
// `useSessionEvents`). We keep `credentials: "same-origin"` so the cookie
// rides along too. Error mapping mirrors `listApi`/`detailApi`:
//   401 → throw Error("UNAUTHENTICATED")  (global TokenEntryGate kicks in)
//   404 → throw Error("NOT_FOUND")
//   other non-2xx → throw server `{error}` / text body, else `HTTP <status>`

import { backgroundHeaders } from "./backgroundRequest";

/** One live gateway session (the `SessionView` the backend serializes —
 *  `crates/patele-im/src/gateway.rs::SessionView`). `sid` is the gateway
 *  `s{n}` id. */
export interface SessionView {
  sid: string;
  project: string;
  role: string;
  vendor: string;
  current: boolean;
  /** What the session is DOING: `working` | `idle` | `stale` | `stuck`, or
   *  `detached`. NOT a liveness flag — see `residency`. */
  status: string;
  /** Whether patele is HOLDING an execution attachment: `resident` |
   *  `released` | `stopped` | `detached` | `external`. Optional for
   *  backward-compat; absent reads as resident. */
  residency?: string;
  last_activity_seconds?: number | null;
  /** Wire protocol: `"stream-json"` (the薄/default, no pane) | `"terminal"`
   *  (advanced, owns a tmux/rmux pane). Optional for backward-compat — a
   *  session that predates the field is treated as terminal-capable. */
  protocol?: string;
  /** Where the session runs: `"local"` (reserved; ignored in the UI). */
  host?: string;
  /** v0.8.22 P0-3 — RFC3339 spawn time, read from `meta.json`. Optional for
   *  backward-compat / a session whose meta couldn't be resolved. */
  created_at?: string;
  /** v0.8.22 P0-3 — RFC3339 last-turn-completion time, read from
   *  `meta.json`. Drives recency sort/relative-time display server-side; the
   *  live rail list already arrives sorted `last_active` desc. */
  last_active?: string;
  /** v0.8.22 P1 — user-facing session title (session-title system), read
   *  from `meta.json`. `null`/absent until the first user message is
   *  auto-titled (or a vendor/explicit title is set) — render `role`/`sid`
   *  as the fallback (unchanged from before this field existed). */
  title?: string | null;
  /** v0.8.22 P1 — turns.jsonl line count. */
  turn_count?: number;
  /** v0.8.22 P1 — accrued priced cost (USD); `null` when nothing priced yet. */
  cost_usd?: number | null;
  tokens_total?: number | null;
  model?: string | null;
  parent_sid?: string | null;
  delegation_depth?: number;

}

/** One history event from `GET /api/v1/sessions/{sid}` — a mirrored turn
 *  (`crates/patele-web/src/routes/sessions_api.rs::turn_to_event`). Used to
 *  seed a reopened per-session transcript before live SSE takes over. */
export interface OutboundAttachmentRef {
  /** Stored basename under the owning project's `.patele/uploads/`. */
  id: string;
  /** Human-readable source name. */
  name: string;
  kind: "image" | "file";
  size: number;
}

export interface SessionHistoryEvent {
  turn_id: string;
  ts: string;
  role: string;
  user: string;
  assistant: string;
  /** Reference metadata only — never bytes, base64, daemon paths, or URLs. */
  attachments?: OutboundAttachmentRef[];
  status?: TurnStatus;
}

export interface SessionHistory {
  sid: string;
  events: SessionHistoryEvent[];
  next_before: string | null;
  has_more: boolean;
  /** Set by `getHistory` when the server answered `304 Not Modified` for the
   *  `If-None-Match` ETag we sent: `events` is empty and the caller keeps its
   *  previous rows. */
  notModified?: boolean;
  /** Strong ETag of this history snapshot (`ETag` response header). */
  etag?: string;
}

export interface ReadRequestOptions {
  signal?: AbortSignal;
  background?: boolean;
}

/** Authenticated same-origin URL for one project attachment. Hardcoded path
 * construction keeps `data:`/`blob:` and agent-supplied URLs out of the DOM. */
export function projectUploadUrl(slug: string, id: string): string {
  return `/api/v1/projects/${encodeURIComponent(slug)}/uploads/${encodeURIComponent(id)}`;
}

/** Context-window usage for a session (`SessionStatus.context`). `pct` is a
 *  float 0–100. `null` on the parent when a brand-new session hasn't completed
 *  a turn yet (no context numbers to report). */
export interface SessionContext {
  /** Tokens occupying the window; `null` when no channel reports occupancy
   *  (a just-resumed ACP session, a vendor with no usage surface). Never
   *  render a null as `0` — an empty context is a different claim. */
  used_tokens: number | null;
  window_tokens: number;
  /** `null` whenever either half is unknown. */
  pct: number | null;
  /** How the numbers were obtained: `reported` (vendor stated occupancy) /
   *  `derived` (computed from per-turn tokens) / `probed` (pulled from the
   *  vendor's own status command) / `unknown`. */
  source?: "reported" | "derived" | "probed" | "unknown";
}

export interface TurnStatus {
  model?: string | null;
  context?: SessionContext | null;
  turn: number;
  cost_usd?: number | null;
  tokens_total?: number | null;
}

/** Per-session statusline payload from `GET /api/v1/sessions/{sid}/status`
 *  (`crates/patele-im` `ThreadStatus` → `ThreadStatus::status_suffix()`).
 *  `status_line` is the server-rendered, ready-to-display line (prefer it
 *  verbatim when present); `model` / `context` are the structured fields for
 *  styling / fallback. ALL three are `null` for a brand-new session that has
 *  not completed a turn yet. */
export interface SessionStatus {
  sid: string;
  model: string | null;
  /** Reasoning-effort token (`low`/`medium`/`high`/`max`), `null` on models/
   *  builds with no effort axis. */
  effort?: string | null;
  context: SessionContext | null;
  status_line: string | null;
}

/** One pending or short-lived failed delayed user message. */
export interface ScheduledItem {
  id: string;
  sid: string;
  project: string;
  text: string;
  send_at: string;
  created_at: string;
  created_by: string;
  status: "pending" | "failed";
  fail_reason?: string | null;
}

/** Build the per-project sessions URL (gateway `s{n}` list). */
export function sessionsUrl(slug: string): string {
  return `/api/v1/projects/${encodeURIComponent(slug)}/sessions`;
}

/** Build the per-session base URL (`/api/v1/sessions/{sid}`). */
export function sessionUrl(sid: string): string {
  return `/api/v1/sessions/${encodeURIComponent(sid)}`;
}

async function getJson<T>(url: string, options: ReadRequestOptions = {}): Promise<T> {
  let res: Response;
  const headers = options.background
    ? backgroundHeaders({ Accept: "application/json" })
    : { Accept: "application/json" };
  try {
    res = await fetch(url, {
      headers,
      credentials: "same-origin",
      ...(options.signal ? { signal: options.signal } : {}),
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as T;
}

async function postJson<T>(url: string, body: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as T;
}

async function patchJson<T>(url: string, body: unknown): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      method: "PATCH",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as T;
}

async function errorMessage(res: Response): Promise<string> {
  const fallback = `HTTP ${res.status}`;
  const contentType = res.headers.get("content-type") ?? "";
  try {
    if (contentType.includes("application/json")) {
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

/** `GET /api/v1/projects/{slug}/sessions` — the gateway `s{n}` session list
 *  for one project (the per-session switcher source). Empty array when the
 *  project has no live session. */
export function listSessions(slug: string, options: ReadRequestOptions = {}): Promise<SessionView[]> {
  return getJson<SessionView[]>(sessionsUrl(slug), options);
}

/** `GET /api/v1/sessions/{sid}` — mirrored history to seed a reopened page.
 *
 *  `options.etag` sends `If-None-Match`: the server answers `304 Not
 *  Modified` (no body) when the snapshot is unchanged, returned as
 *  `{...empty, notModified: true}` so the caller skips re-rendering. The
 *  ETag is exposed on `history.etag` for the next poll. */
export function getHistory(
  sid: string,
  page: { before?: string; limit?: number } = {},
  options: { etag?: string; background?: boolean } = {},
): Promise<SessionHistory> {
  const params = new URLSearchParams();
  if (page.limit !== undefined) params.set("limit", String(page.limit));
  if (page.before) params.set("before", page.before);
  const query = params.toString();
  const url = `${sessionUrl(sid)}${query ? `?${query}` : ""}`;
  if (!options.etag && !options.background) {
    // Keep the plain call shape (headers object, no cache override) for
    // non-conditioned reads.
    return getJson<SessionHistory>(url);
  }
  const headers: Record<string, string> = { Accept: "application/json" };
  if (options.etag) headers["If-None-Match"] = options.etag;
  const init: RequestInit = {
    headers: options.background ? backgroundHeaders(headers) : headers,
    credentials: "same-origin",
  };
  if (options.etag) init.cache = "no-store";
  return fetch(url, init).then(async (res) => {
    if (res.status === 401) throw new Error("UNAUTHENTICATED");
    if (res.status === 404) throw new Error("NOT_FOUND");
    if (res.status === 304) {
      return {
        sid,
        events: [],
        next_before: null,
        has_more: false,
        notModified: true,
        etag: res.headers.get("etag") ?? options.etag,
      };
    }
    if (!res.ok) throw new Error(await errorMessage(res));
    const history = (await res.json()) as SessionHistory;
    const etag = res.headers.get("etag");
    if (etag) history.etag = etag;
    return history;
  });
}

/** One finished step in full — `GET /api/v1/sessions/{sid}/steps/{step_id}`.
 *  `input` is the call's arguments (pretty JSON / command / path / query);
 *  `output` what it returned, or a reasoning block's text. Each field is
 *  capped server-side; `truncated` says one was cut. */
export interface StepRecord {
  step_id: string;
  ts: string;
  kind: string;
  name: string;
  input?: string;
  output?: string;
  truncated: boolean;
}

/** Fetch a finished step. Rejects `NOT_FOUND` while the step still runs. */
export function getStep(
  sid: string,
  stepId: string,
  options: ReadRequestOptions = {},
): Promise<StepRecord> {
  return getJson<StepRecord>(
    `${sessionUrl(sid)}/steps/${encodeURIComponent(stepId)}`,
    options,
  );
}

/** `GET /api/v1/sessions/{sid}/status` — the per-session statusline (model +
 *  context-window usage). A brand-new session reports `model`/`context`/
 *  `status_line` all `null`. 404 (unknown sid) maps to NOT_FOUND, 503 (no live
 *  gateway, standalone web) lifts the server `{error}` body; the SessionView
 *  caller catches any failure and simply hides the bar. */
export function getSessionStatus(sid: string): Promise<SessionStatus> {
  return getJson<SessionStatus>(`${sessionUrl(sid)}/status`);
}

/** `POST /api/v1/sessions/{sid}/turn` — submit a user turn. 202
 *  `{accepted:true}`; the reply + progress arrive over the SSE stream.
 *  `attachments` (optional) names previously-uploaded files; the server
 *  weaves them into the turn text (IM-grammar parity). */
export function submitTurn(
  sid: string,
  text: string,
  attachments?: import("./attachmentsApi").TurnAttachment[],
): Promise<{ accepted: boolean }> {
  const body =
    attachments && attachments.length > 0 ? { text, attachments } : { text };
  return postJson<{ accepted: boolean }>(`${sessionUrl(sid)}/turn`, body);
}

/** Queue rows for one session, already ordered by `send_at` server-side. */
export function listScheduled(sid: string): Promise<ScheduledItem[]> {
  return getJson<ScheduledItem[]>(`${sessionUrl(sid)}/scheduled`);
}

/** Schedule a one-shot normal user turn using the daemon-local strict parser. */
export function createScheduled(
  sid: string,
  text: string,
  when: string,
): Promise<ScheduledItem> {
  return postJson<ScheduledItem>(`${sessionUrl(sid)}/scheduled`, { text, when });
}

/** `PATCH /api/v1/sessions/{sid}/scheduled/{id}` — edit a pending scheduled
 *  message's text and/or fire time (`when` uses the same daemon parser as
 *  creation; omit it to keep the current time untouched). */
export function editScheduled(
  sid: string,
  id: string,
  patch: { text?: string; when?: string },
): Promise<ScheduledItem> {
  return patchJson<ScheduledItem>(
    `${sessionUrl(sid)}/scheduled/${encodeURIComponent(id)}`,
    patch,
  );
}

/** Cancel a pending row or dismiss a retained failure. */
export async function cancelScheduled(
  sid: string,
  id: string,
): Promise<{ cancelled: boolean; id: string }> {
  const res = await fetch(`${sessionUrl(sid)}/scheduled/${encodeURIComponent(id)}`, {
    method: "DELETE",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as { cancelled: boolean; id: string };
}

/** One recurring cron task bound to a session (`GET /sessions/{sid}/cron-tasks`). */
export interface CronTaskItem {
  id: string;
  sid: string;
  project: string;
  text: string;
  cron: string;
  enabled: boolean;
  created_at: string;
  created_by?: string | null;
  last_run_at?: string | null;
  last_error?: string | null;
  /** Next fire time in daemon-local cron evaluation (UTC RFC3339). */
  next_run_at?: string | null;
  /** Session title (global list only). */
  title?: string | null;
  /** True when no session exists yet (created lazily at first run). */
  deferred?: boolean;
}

export interface CronPreview {
  valid: boolean;
  cron: string;
  normalized: string;
  next: string[];
  timezone: string;
}

/** Every cron task the caller can see, across all projects/sessions. */
export function listAllCronTasks(): Promise<{ tasks: CronTaskItem[] }> {
  return getJson<{ tasks: CronTaskItem[] }>("/api/v1/cron-tasks");
}

export function listCronTasks(sid: string): Promise<CronTaskItem[]> {
  return getJson<CronTaskItem[]>(`${sessionUrl(sid)}/cron-tasks`);
}

export function createCronTask(
  sid: string,
  text: string,
  cron: string,
): Promise<CronTaskItem> {
  return postJson<CronTaskItem>(`${sessionUrl(sid)}/cron-tasks`, { text, cron });
}

/** Create a recurring task for a NEW session in `project`; the session is
 *  created lazily at the first due run (no empty session before then). */
export function createProjectCronTask(
  project: string,
  body: {
    text: string;
    cron: string;
    vendor?: string;
    model?: string;
    effort?: string;
  },
): Promise<CronTaskItem> {
  return postJson<CronTaskItem>(
    `/api/v1/projects/${encodeURIComponent(project)}/cron-tasks`,
    body,
  );
}

export function updateCronTask(
  sid: string,
  id: string,
  patch: { text?: string; cron?: string; enabled?: boolean },
): Promise<CronTaskItem> {
  return patchJson<CronTaskItem>(
    `${sessionUrl(sid)}/cron-tasks/${encodeURIComponent(id)}`,
    patch,
  );
}

export async function deleteCronTask(
  sid: string,
  id: string,
): Promise<{ deleted: boolean; id: string }> {
  const res = await fetch(`${sessionUrl(sid)}/cron-tasks/${encodeURIComponent(id)}`, {
    method: "DELETE",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as { deleted: boolean; id: string };
}

export function updateProjectCronTask(
  project: string,
  id: string,
  patch: { text?: string; cron?: string; enabled?: boolean },
): Promise<CronTaskItem> {
  return patchJson<CronTaskItem>(
    `/api/v1/projects/${encodeURIComponent(project)}/cron-tasks/${encodeURIComponent(id)}`,
    patch,
  );
}

export async function deleteProjectCronTask(
  project: string,
  id: string,
): Promise<{ deleted: boolean; id: string }> {
  const res = await fetch(
    `/api/v1/projects/${encodeURIComponent(project)}/cron-tasks/${encodeURIComponent(id)}`,
    {
      method: "DELETE",
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    },
  );
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as { deleted: boolean; id: string };
}

/** Update either a session-bound task or a deferred new-session task. */
export function updateCronTaskItem(
  task: Pick<CronTaskItem, "sid" | "project" | "id">,
  patch: { text?: string; cron?: string; enabled?: boolean },
): Promise<CronTaskItem> {
  if (!task.sid) return updateProjectCronTask(task.project, task.id, patch);
  return updateCronTask(task.sid, task.id, patch);
}

/** Delete either a session-bound task or a deferred new-session task. */
export function deleteCronTaskItem(
  task: Pick<CronTaskItem, "sid" | "project" | "id">,
): Promise<{ deleted: boolean; id: string }> {
  if (!task.sid) return deleteProjectCronTask(task.project, task.id);
  return deleteCronTask(task.sid, task.id);
}

/** Validate a cron expression against the server parser + next runs. */
export async function previewCron(cron: string): Promise<CronPreview> {
  const res = await fetch("/api/v1/cron/preview", {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json", Accept: "application/json" },
    body: JSON.stringify({ cron }),
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as CronPreview;
}

/** Daemon-local timezone used by both IM and REST wall-clock parsing. */
let daemonTimezoneCache: Promise<string> | null = null;

/** The daemon's timezone is a per-machine constant: fetch it once per page
 *  load (SessionView used to re-request `/capabilities` on every mount). A
 *  failed fetch is not cached so the next mount retries. */
export async function getDaemonTimezone(): Promise<string> {
  if (!daemonTimezoneCache) {
    daemonTimezoneCache = getJson<{ daemon_timezone?: string }>("/api/v1/capabilities")
      .then((response) => response.daemon_timezone || "local")
      .catch((error) => {
        daemonTimezoneCache = null;
        throw error;
      });
  }
  return daemonTimezoneCache;
}

/** What the VENDOR's own title surface did with a rename:
 *  - `pushed` — the agent's own session-title surface now carries it, so the
 *    session reads the same in the agent's own UI.
 *  - `deferred` — the vendor HAS a title surface but it wasn't reachable
 *    (stopped session / no transcript yet); `detail` says why.
 *  - `unsupported` — that vendor exposes no session-title API at all. */
export interface VendorTitleSync {
  state: "pushed" | "deferred" | "unsupported";
  detail?: string;
}

/** `PATCH /api/v1/sessions/{sid}` result. */
export interface RenameResult {
  sid: string;
  title: string;
  /** The title this replaced; `null` when the session had none yet. */
  previous?: string | null;
  vendor?: string;
  vendor_sync?: VendorTitleSync;
}

/** `PATCH /api/v1/sessions/{sid}` — rename a session's user-facing title
 *  (v0.8.22 P1 session-title system). Works on a live OR a stopped session.
 *  The server rule-truncates the title (whitespace-collapsed, capped ~40
 *  chars — never an LLM call), records it as the STICKY user-source (never
 *  later overwritten by the first-message auto-title or a vendor `ai-title`),
 *  and mirrors it to the vendor's own title surface — `vendor_sync` reports
 *  what actually happened there. */
export function renameSession(sid: string, title: string): Promise<RenameResult> {
  return patchJson<RenameResult>(sessionUrl(sid), { title });
}

/** `POST /api/v1/sessions/{sid}/interrupt` — interrupt the session's
 *  CURRENTLY-RUNNING turn WITHOUT destroying it: the session stays live
 *  (context preserved), so the user can then `/model` switch or send a
 *  follow-up. Reaches the adapter out-of-band,
 *  so it stops the turn even while it's mid-stream. 200 `{interrupted:true}`. */
export function interruptSession(sid: string): Promise<{ interrupted: boolean }> {
  return postJson<{ interrupted: boolean }>(`${sessionUrl(sid)}/interrupt`, {});
}

/** `POST /api/v1/sessions/{sid}/model` — switch the session's model IN PLACE.
 *  The daemon routes it as the vendor's `/model <id>` directive (the adapter
 *  verifies the effective model afterwards, so a rejected id fails here) and
 *  PERSISTS the pick in `meta.json`, so a release/restart resumes at it.
 *  `applied:false` = the session held no process; the pick is recorded for the
 *  next resume. */
export function setSessionModel(
  sid: string,
  model: string,
): Promise<{ model: string; applied: boolean }> {
  return postJson<{ model: string; applied: boolean }>(`${sessionUrl(sid)}/model`, {
    model,
  });
}

/** `POST /api/v1/sessions/{sid}/vendor` — switch an existing session's
 *  backend between the two Pi-compatible binaries (`pi-bolt` ↔ `pi`). A live
 *  session is respawned immediately on the new backend; a stopped one records
 *  the choice for its next resume. */
export function setSessionVendor(
  sid: string,
  vendor: string,
): Promise<{ vendor: string; applied: boolean }> {
  return postJson<{ vendor: string; applied: boolean }>(`${sessionUrl(sid)}/vendor`, {
    vendor,
  });
}

/** `POST /api/v1/sessions/{sid}/effort` — switch the session's THINKING LEVEL
 *  in place, using pi's own ladder. The daemon routes it as `/effort <level>`
 *  (the adapter verifies it against the vendor's `get_state`) and PERSISTS the
 *  pick in `meta.json` + `status.json`, so a release/restart resumes at it.
 *  `applied:false` = the session held no process; the pick is recorded. */
export function setSessionEffort(
  sid: string,
  effort: string,
): Promise<{ effort: string; applied: boolean }> {
  return postJson<{ effort: string; applied: boolean }>(`${sessionUrl(sid)}/effort`, {
    effort,
  });
}

/** `DELETE /api/v1/sessions/{sid}` — delete the session itself: its records
 *  (`turns.jsonl`, `steps.jsonl`), its vendor context (the Pi sidecar) and its
 *  `meta.json`, so the list entry disappears too. Irreversible. */
export async function deleteSession(sid: string): Promise<{ deleted: boolean }> {
  const res = await fetch(sessionUrl(sid), {
    method: "DELETE",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as { deleted: boolean };
}

/** Public share state for one chat (`GET /api/v1/sessions/{sid}/share`). */
export interface SessionShare {
  sid: string;
  shared: boolean;
  /** The public id (`/share/<share_id>`) while shared; `null` otherwise. */
  share_id: string | null;
  /** Origin-relative public link (`/share/<id>`) while shared; `null` otherwise. */
  path: string | null;
  title?: string | null;
  created_at?: string | null;
}

/** `GET /api/v1/sessions/{sid}/share` — is this chat shared, and under which id. */
export function getSessionShare(sid: string): Promise<SessionShare> {
  return getJson<SessionShare>(`${sessionUrl(sid)}/share`);
}

/** `POST /api/v1/sessions/{sid}/share` — create the share link, or keep it;
 *  pass `shareId` to set a custom id (re-keys the share: the old link dies).
 *  The server validates the id against the share alphabet (no 0/1/4/i/l/o). */
export function setSessionShare(sid: string, shareId?: string): Promise<SessionShare> {
  const body = shareId === undefined ? {} : { share_id: shareId };
  return postJson<SessionShare>(`${sessionUrl(sid)}/share`, body);
}

/** One share row from `GET /api/v1/shares` (Settings → 分享). */
export interface ShareListEntry {
  id: string;
  sid: string;
  /** Owning project slug; `null` for an orphan share (admin-only). */
  project: string | null;
  title: string;
  path: string;
  created_at: string;
  created_by?: string | null;
}

/** `GET /api/v1/shares` — every share the caller may manage. */
export function listShares(): Promise<{ shares: ShareListEntry[] }> {
  return getJson<{ shares: ShareListEntry[] }>("/api/v1/shares");
}

/** `DELETE /api/v1/sessions/{sid}/share` — revoke the public link (idempotent). */
export async function deleteSessionShare(
  sid: string,
): Promise<{ sid: string; shared: false; removed: boolean }> {
  const res = await fetch(`${sessionUrl(sid)}/share`, {
    method: "DELETE",
    credentials: "same-origin",
    headers: { Accept: "application/json" },
  });
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 404) throw new Error("NOT_FOUND");
  if (!res.ok) throw new Error(await errorMessage(res));
  return (await res.json()) as { sid: string; shared: false; removed: boolean };
}

/** Options for {@link createSession}. */
export interface CreateSessionOpts {
  vendor?: string;
  /** Wire protocol for the new session. Omitted → server defaults to
   *  `"stream-json"` (the薄/default path); pass `"terminal"` for the advanced
   *  pane-backed session (terminal mirror / attach). */
  protocol?: "stream-json" | "terminal" | "acp";
  /** v0.8.24 A-U3 — explicit model id, omit for the vendor default. */
  model?: string;
  /** v0.8.24 A-U3 — explicit reasoning-effort token, the agent's own value
   *  verbatim (there is no shared ladder across agents — see `GET
   *  /api/v1/models`); omit for the agent default. */
  effort?: string;
}

export interface CreateSessionResult {
  sid: string;
}

/** `POST /api/v1/projects/{slug}/sessions` — mint a fresh session sid. */
export function createSession(
  slug: string,
  opts: CreateSessionOpts,
): Promise<CreateSessionResult> {
  const body: Record<string, unknown> = {};
  if (opts.vendor) body.vendor = opts.vendor;
  if (opts.protocol) body.protocol = opts.protocol;
  if (opts.model) body.model = opts.model;
  if (opts.effort) body.effort = opts.effort;
  return postJson<CreateSessionResult>(sessionsUrl(slug), body);
}

// ── v0.8.21 history / resume / external-import ───────────────────────────────

/** A stopped patele session from `GET .../sessions/history`. */
export interface HistorySessionView {
  sid: string;
  slug: string;
  vendor: string;
  protocol: string;
  role: string;
  owner: string;
  vendor_uuid: string;
  created_at: string;
  last_active: string;
  origin: "patele" | "adopted";
  /** True when the vendor transcript still exists → precise `--resume`. */
  transcript_present: boolean;
  /** v0.8.22 P1 — user-facing session title, when set. */
  title?: string | null;
  /** v0.8.22 P1 — turns.jsonl line count. */
  turn_count?: number;
  /** v0.8.22 P1 — accrued priced cost (USD); `null` when nothing priced yet. */
  cost_usd?: number | null;
}

/** Fetch stopped patele sessions for a project (lazy — call on expand). */
export function listHistorySessions(
  slug: string,
  options: ReadRequestOptions = {},
): Promise<HistorySessionView[]> {
  return getJson<HistorySessionView[]>(`${sessionsUrl(slug)}/history`, options);
}

/** Re-activate a stopped session. Returns `{sid}`. */
export function resumeSession(slug: string, sid: string): Promise<{ sid: string }> {
  return postJson<{ sid: string }>(
    `${sessionsUrl(slug)}/${encodeURIComponent(sid)}/resume`,
    {},
  );
}

// ── rail polling (one request, ETag/304) ─────────────────────────────────────

/** One project's rail entry from `GET /api/v1/rail`: live sessions + stopped
 *  history rows, the two lists the sidebar renders. */
export interface RailProject {
  live: SessionView[];
  history: HistorySessionView[];
}

export interface RailSnapshot {
  projects: Record<string, RailProject>;
  /** Session ids that carry at least one cron task (sidebar clock icon). */
  cron_sids?: string[];
  /** Session ids with a future scheduled occurrence (sidebar badge count). */
  scheduled_sids?: string[];
}

export interface RailResponse {
  /** `true` when the server answered `304 Not Modified` — keep current state. */
  notModified: boolean;
  /** Strong ETag of the last full snapshot, for the next `If-None-Match`. */
  etag?: string;
  snapshot?: RailSnapshot;
}

/** `GET /api/v1/rail` — every visible project's live + history rows in ONE
 *  request (replaces the per-project `listSessions` + `listHistorySessions`
 *  polling fan-out). Sends `If-None-Match` when `etag` is given: an unchanged
 *  rail costs one 304 with no body and no re-render. */
export async function fetchRail(
  etag?: string,
  options: ReadRequestOptions = {},
): Promise<RailResponse> {
  const headers: Record<string, string> = { Accept: "application/json" };
  if (etag) headers["If-None-Match"] = etag;
  const init: RequestInit = {
    headers: options.background ? backgroundHeaders(headers) : headers,
    credentials: "same-origin",
  };
  if (etag) init.cache = "no-store";
  const res = await fetch("/api/v1/rail", init);
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (res.status === 304) {
    return { notModified: true, etag: res.headers.get("etag") ?? etag };
  }
  if (!res.ok) throw new Error(await errorMessage(res));
  const snapshot = (await res.json()) as RailSnapshot;
  const nextEtag = res.headers.get("etag") ?? undefined;
  return { notModified: false, etag: nextEtag, snapshot };
}
