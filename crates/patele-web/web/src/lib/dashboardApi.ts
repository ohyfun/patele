// V0.3.2 F54 — dashboard-local fetch wrapper.
//
// We intentionally do NOT extend `lib/api.ts` here: F58 will rewrite the
// V0.3.2 surface of `api.ts` (token plumbing, write-action helpers, JSON
// error envelope), and dragging a half-built wrapper through that PR
// makes review noisy. The dashboard owns these two helpers; F58 may
// fold them into the unified client later.
//
// Shape mirrors `crates/patele-web/src/views.rs::DashboardRow` exactly
// (the askama template and the JSON serializer share the struct). If
// the server adds a field, add it here as optional first — drop the
// optional once the rollout window passes.
//
// V0.4.0 F68 update: `current_phase` removed (phase machinery retired
// in F60). Workflow-aware columns will be added once a workflow-summary
// roll-up endpoint exists; until then the dashboard shows team / kind +
// badge / cost only.

import { backgroundHeaders } from "./backgroundRequest";

/** One row in the dashboard project list — matches the Rust `DashboardRow`
 *  struct's `Serialize` shape. See `docs/interfaces.md` §16.1. */
export interface DashboardRow {
  slug: string;
  /** The project's real working-tree directory (e.g. `/home/u/sdd/sdddemo2`).
   *  Disambiguates collision-suffixed slugs (demo / demo2 / demo3) in the UI —
   *  the sidebar list + new-session project picker show it under the slug. */
  path: string;
  /** Project-bound execution host (`local` or a satellite id). */
  host: string;
  /** Local is always online; satellites reflect the registry heartbeat TTL. */
  host_online: boolean;
  team: string;
  kind: string;
  last_event_label: string;
  badge_class: string;
  badge_label: string;
  cost_label: string;
  /** V0.3.2 F54 — not currently exposed by `/api/v1/projects`; reserved
   *  for a future harness pill. F55's session-detail page carries the
   *  authoritative value; nothing in the dashboard consumes it yet. */
  harness?: string;
  /** True for an ORPHANED registration: in `config.yaml` but its
   *  `.patele/state.json` is gone. Admin-only (the server only emits these to
   *  the admin). The rail flags them and offers a deregister action. Absent ⇒
   *  a healthy project. */
  broken?: boolean;
  /** v0.8.24 Q7 — current git branch of the working tree (read-only,
   *  best-effort from `.git/HEAD`). Absent ⇒ not a git repo → the composer
   *  hides the branch dimension. */
  current_branch?: string | null;
}

/** GET `/api/v1/projects`. Returns the parsed array on 2xx.
 *
 *  Throws `new Error('UNAUTHENTICATED')` on 401 so the caller can branch
 *  into the token-expired UI without parsing a status code; throws a
 *  generic `Error` with the response status for any other non-2xx so
 *  the dashboard can surface a useful message. The network-failure
 *  branch (TypeError from fetch) propagates verbatim. */
export interface DashboardRequestOptions {
  signal?: AbortSignal;
  background?: boolean;
}

// Conditional-GET memo: the dashboard route serves a strong ETag, so an
// unchanged project list answers 304 with no body (and no re-render work).
let dashboardEtag: string | null = null;
let dashboardRows: DashboardRow[] | null = null;

export async function fetchDashboard(options: DashboardRequestOptions = {}): Promise<DashboardRow[]> {
  const headers = new Headers(options.background ? backgroundHeaders() : undefined);
  if (dashboardEtag) headers.set("If-None-Match", dashboardEtag);
  const init: RequestInit = { credentials: "same-origin" };
  if (options.signal) init.signal = options.signal;
  if (options.background) init.headers = headers;
  else if (dashboardEtag) init.headers = headers;
  const resp = await fetch("/api/v1/projects", init);
  if (resp.status === 401) {
    dashboardEtag = null;
    dashboardRows = null;
    throw new Error("UNAUTHENTICATED");
  }
  if (resp.status === 304 && dashboardRows) {
    return dashboardRows;
  }
  if (!resp.ok) {
    throw new Error(`/api/v1/projects: ${resp.status}`);
  }
  const rows = (await resp.json()) as DashboardRow[];
  const etag = resp.headers.get("etag");
  dashboardEtag = etag;
  dashboardRows = rows;
  return rows;
}

/** The created-project resource returned by a 201 from `POST /api/v1/projects`
 *  (`crates/patele-web/src/routes/projects.rs::CreatedProject`). */
export interface CreatedProject {
  slug: string;
  host: string;
  path: string;
  /** The directory already was this project (HTTP 200, not 201): one
   *  directory is one project, so the existing one came back (#239). */
  existing: boolean;
}

export interface CreateProjectOpts {
  host?: string;
  team?: string;
}

/** `POST /api/v1/projects` — scaffold + register a brand-new project so the
 *  per-session chat "新建项目" flow can then create a session under it.
 *
 *  Body `{slug, path}` (team is intentionally omitted so the backend defaults
 *  it to `dev`). On 2xx returns the created `{slug, path}`.
 *
 *  Unlike `sessionsApi.postJson`, this DOES read the JSON error envelope
 *  (`{ok:false, error}`) on a non-2xx so the caller gets a human-readable
 *  message — critically, a 409 surfaces "project already exists: <slug>"
 *  rather than a bare `HTTP 409`. 401 still throws `Error("UNAUTHENTICATED")`
 *  so the global TokenEntryGate can branch on it. */
export async function createProject(
  slug: string,
  path: string,
  opts: CreateProjectOpts = {},
): Promise<CreatedProject> {
  const body: Record<string, unknown> = { slug, path };
  if (opts.host) body.host = opts.host;
  if (opts.team) body.team = opts.team;
  let resp: Response;
  try {
    resp = await fetch("/api/v1/projects", {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json", Accept: "application/json" },
      body: JSON.stringify(body),
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  if (resp.status === 401) {
    throw new Error("UNAUTHENTICATED");
  }
  if (!resp.ok) {
    // The backend returns `{ok:false, error:<msg>}`; lift the message so the
    // user sees "project already exists: <slug>" / the slug/path complaint,
    // not just the status code. Fall back to the status if the body is
    // missing or unparseable.
    let detail = `HTTP ${resp.status}`;
    try {
      const data = (await resp.json()) as { error?: string };
      if (data && typeof data.error === "string" && data.error.length > 0) {
        detail = data.error;
      }
    } catch {
      // keep the status-code fallback
    }
    throw new Error(detail);
  }
  const created = (await resp.json()) as Omit<CreatedProject, "existing">;
  return { ...created, existing: resp.status === 200 };
}

/** `DELETE /api/v1/projects/{slug}` — DEREGISTER ONLY. Removes the slug from
 *  patele's registry (`config.yaml`) and stops its live sessions via the spine.
 *  NEVER touches the project directory or its `.patele` (both stay on disk;
 *  re-runnable with `patele init`). Returns `{removed, sessions_stopped}`.
 *
 *  401 → `Error("UNAUTHENTICATED")` (global re-auth gate). 403 (not your
 *  project) / 404 (slug not registered) lift the server's `{error}` message so
 *  the caller can toast it; otherwise falls back to the status code. */
export async function deleteProject(
  slug: string,
): Promise<{ removed: boolean; sessions_stopped: string[] }> {
  let resp: Response;
  try {
    resp = await fetch(`/api/v1/projects/${encodeURIComponent(slug)}`, {
      method: "DELETE",
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  if (resp.status === 401) {
    throw new Error("UNAUTHENTICATED");
  }
  if (!resp.ok) {
    let detail = `HTTP ${resp.status}`;
    try {
      const data = (await resp.json()) as { error?: string };
      if (data && typeof data.error === "string" && data.error.length > 0) {
        detail = data.error;
      }
    } catch {
      // keep the status-code fallback
    }
    throw new Error(detail);
  }
  return (await resp.json()) as { removed: boolean; sessions_stopped: string[] };
}
