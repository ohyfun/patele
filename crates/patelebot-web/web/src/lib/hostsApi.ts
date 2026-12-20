// REST client for the host report (`GET /api/v1/hosts` + `/{host}`) used by
// the home view's project host picker.
//
// Backend SoT: `crates/patelebot-web/src/routes/hosts.rs`.

import { httpError } from "./httpError";

/** One agent vendor's health on a host (`AgentHealth`). */
export interface AgentHealth {
  vendor: string;
  harness_id: string;
  installed: boolean;
  version: string | null;
  bin: string;
  mcp_registered: boolean;
  /** How patelebot exposes its tools to this vendor. */
  tool_surface: "native_mcp_config" | "managed_session_bridge" | "unknown";
  /** Honest explanation for managed-session-only tool surfaces. */
  tool_surface_note?: string | null;
  /** `ready` | `needs_config` | `not_installed`. */
  status: string;
  /** Copy-paste remediation when not ready; null when ready. */
  hint: string | null;
}

/** Collection row for `GET /api/v1/hosts` (`HostSummary`). */
export interface HostSummary {
  host: string;
  hostname: string;
  is_local: boolean;
  /** `online` | `offline` (satellite heartbeat freshness; local always online). */
  status?: string;
  agent_count: number;
  agents_ready: number;
  /** Unix seconds of the last satellite heartbeat — the age anchor behind the
   *  roster's "已离线 N 天" hint. Absent for `local` (always online). */
  last_heartbeat_unix?: number;
}

/** `GET /api/v1/hosts` response (`HostsResponse`). */
export interface HostsResponse {
  hosts: HostSummary[];
}

/** `GET /api/v1/hosts/{host}` detail (`HostDetail`). */
export interface HostDetail {
  host: string;
  hostname: string;
  is_local: boolean;
  os: string;
  arch: string;
  patelebot_version: string;
  agents: AgentHealth[];
  /** Projects registered on THIS host (local: the daemon registry; satellite:
   *  its own `~/.patelebot` registry as reported at heartbeat). A remote spawn
   *  is only possible into a slug listed here. */
  projects?: HostProjectView[];
}

export interface HostProjectView {
  slug: string;
  path: string;
  cataloged: boolean;
  catalog_slug: string | null;
}

/** `GET /api/v1/hosts` — list every host (today just `local`). */
export function getHosts(): Promise<HostsResponse> {
  return getJson<HostsResponse>("/api/v1/hosts");
}

/** `GET /api/v1/hosts/{host}` — one host's full agent report. `refresh` forces
 *  a re-probe (bypasses the daemon-lifetime cache). */
export function getHostDetail(host: string, refresh = false): Promise<HostDetail> {
  const q = refresh ? "?refresh=true" : "";
  return getJson<HostDetail>(`/api/v1/hosts/${encodeURIComponent(host)}${q}`);
}

async function getJson<T>(url: string): Promise<T> {
  let res: Response;
  try {
    res = await fetch(url, {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw await httpError(res);
  return (await res.json()) as T;
}
