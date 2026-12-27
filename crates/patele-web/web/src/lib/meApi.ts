// v0.8.18 档1 — GET /api/v1/me: the caller's identity, so the SPA keeps user
// management + global IM credentials owner-only while opening shared and
// project-owned surfaces. Backend SoT: routes/api_v1.rs (handle_me).

import { httpError } from "./httpError";

export interface Me {
  /** `"admin"` for the owner (bootstrap token), else the tenant id. */
  id: string;
  /** `"owner"` for the admin, else the tenant's handle. */
  handle: string;
  is_admin: boolean;
}

let cachedMe: Me | null = null;
let inflightMe: Promise<Me> | null = null;

/** Drop the cached identity (login/logout). */
export function clearMeCache(): void {
  cachedMe = null;
  inflightMe = null;
}

/** Shared `/api/v1/me` fetch: one request per page across every consumer. */
export function getMeCached(): Promise<Me> {
  if (cachedMe) return Promise.resolve(cachedMe);
  if (inflightMe) return inflightMe;
  const request = getMe()
    .then((me) => {
      cachedMe = me;
      return me;
    })
    .finally(() => {
      if (inflightMe === request) inflightMe = null;
    });
  inflightMe = request;
  return request;
}

export async function getMe(): Promise<Me> {
  let res: Response;
  try {
    res = await fetch("/api/v1/me", {
      headers: { Accept: "application/json" },
      credentials: "same-origin",
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw await httpError(res);
  return (await res.json()) as Me;
}
