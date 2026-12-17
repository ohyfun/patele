// REST client for enrollment credentials — the "copy an MCP config an external
// agent can paste" surface.
//
// Backend SoT: `crates/patelebot-web/src/routes/enroll.rs`
//   GET    /api/v1/enroll                     → credentials the caller owns, NO secrets
//   POST   /api/v1/enroll                     → mint a MACHINE-USER credential
//   POST   /api/v1/projects/{slug}/enroll     → mint a PROJECT-scoped one
//   DELETE /api/v1/enroll/{id}                → revoke
//
// The project-scoped mint is addressed by PATH, not by a `project` field in the
// body: `/api/v1/projects/{slug}/*` is the shape the daemon's single REST ACL
// choke point (`auth::project_acl_layer`) gates, so the caller cannot reach a
// workspace it can't see, and a future project-scoped enroll route inherits the
// gate for free. Both mints return the same shape; only the bearer's scope
// differs.
//
// Auth + error mapping mirror `hostsApi` / `statusApi`:
//   401 → throw Error("UNAUTHENTICATED")  (global TokenEntryGate kicks in)
//   other non-2xx → the server's own `{error}` text via httpError()
//
// The snippets are NOT built here on purpose: their shapes are owned by the
// daemon (one writer per config dialect). A second copy in the SPA is how you
// ship a config that looks right and does not work — this file used to be
// exactly that bug (`transport: "http"`, a key no agent reads, carrying the
// operator's own web login token). The pi-only daemon emits NO snippets: its
// tool surface is the managed-session bridge (see enroll.rs DIALECTS).

import { httpError } from "./httpError";

/** One credential as listed — redacted by construction (no secret field). */
export interface EnrollCredentialView {
  id: string;
  /** `user` = this machine's user (names no project) · `project` = pinned. */
  scope: "user" | "project";
  /** The pinned workspace; absent for a user-scoped credential. */
  project?: string;
  /** patelebot identity every session this credential creates belongs to. */
  owner: string;
  label?: string;
  created_at: string;
  /** `patelebot-enroll:<id>:` — grep-able head, zero secret bytes. */
  bearer_prefix: string;
}

/** One vendor's paste-ready config. */
export interface EnrollSnippet {
  /** The config dialect's vendor tag. The pi-only daemon emits no snippets. */
  vendor: string;
  /** `json` | `toml` — how to merge it. */
  format: string;
  /** Where that vendor reads it, on the PASTING machine. */
  path: string;
  body: string;
}

/** `POST /api/v1/enroll` — the bearer is shown once and never again. */
export interface MintedEnrollment {
  credential: EnrollCredentialView;
  bearer: string;
  url: string;
  snippets: EnrollSnippet[];
  /** Credential would travel in clear text (plain HTTP, non-loopback host). */
  insecure_transport: boolean;
}

/** Body for either mint route: no scope discriminator and no project — the
 *  ROUTE says which scope, and the PATH says which project. */
export interface MintEnrollRequest {
  label?: string;
}

/** Preserve the daemon's order for the copy buttons. The pi-only daemon emits
 *  no snippets (enroll.rs renders no vendor config), so this is verbatim by
 *  contract; the old per-vendor display order died with the vendor dialects. */
export function orderSnippets(snippets: EnrollSnippet[]): EnrollSnippet[] {
  return [...snippets];
}

export async function listEnrollments(): Promise<EnrollCredentialView[]> {
  const res = await request("/api/v1/enroll");
  const body = (await res.json()) as { credentials?: EnrollCredentialView[] };
  return body.credentials ?? [];
}

/** `POST /api/v1/enroll` — a credential for this machine's user (no project).
 *  The label is REQUIRED here: the unlabelled machine-user slot is the daemon's
 *  own credential, so the route refuses a request that does not name a slot. */
export function mintUserEnrollment(
  req: MintEnrollRequest & { label: string },
): Promise<MintedEnrollment> {
  return postMint("/api/v1/enroll", req);
}

/** `POST /api/v1/projects/{slug}/enroll` — pinned to one workspace. */
export function mintProjectEnrollment(
  slug: string,
  req: MintEnrollRequest = {},
): Promise<MintedEnrollment> {
  return postMint(`/api/v1/projects/${encodeURIComponent(slug)}/enroll`, req);
}

async function postMint(url: string, req: MintEnrollRequest): Promise<MintedEnrollment> {
  const res = await request(url, {
    method: "POST",
    headers: { Accept: "application/json", "Content-Type": "application/json" },
    body: JSON.stringify(req),
  });
  return (await res.json()) as MintedEnrollment;
}

export async function revokeEnrollment(id: string): Promise<void> {
  await request(`/api/v1/enroll/${encodeURIComponent(id)}`, { method: "DELETE" });
}

async function request(url: string, init?: RequestInit): Promise<Response> {
  let res: Response;
  try {
    res = await fetch(url, {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
      ...init,
    });
  } catch (e) {
    throw new Error(`network: ${e instanceof Error ? e.message : "connection failed"}`);
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw await httpError(res);
  return res;
}
