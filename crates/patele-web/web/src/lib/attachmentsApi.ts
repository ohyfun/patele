// Composer attachments — the SPA face of the two-step attach flow:
//
//   1. `uploadAttachment(slug, file)`  → POST /api/v1/projects/{slug}/uploads
//      (raw body; the server stores it under `<project>/.patele/uploads/` and
//      returns the absolute path).
//   2. the send names that path in the turn's `attachments[]`
//      (`sessionsApi.submitTurn`), and the server weaves the same
//      `[attachment …]` turn-text lines the IM path emits — every vendor
//      session already knows to `Read` them.

/** Server reply for one stored upload. */
export interface UploadedAttachment {
  /** Absolute daemon-side path — echo it back in the turn's `attachments[]`. */
  path: string;
  kind: "image" | "file";
  /** Sanitized stored name. */
  name: string;
  size: number;
}

/** One attachment named in a turn POST (mirror of the server `TurnAttachment`). */
export interface TurnAttachment {
  kind: "image" | "file";
  path?: string;
  name?: string;
}

async function errorMessage(res: Response, fallback: string): Promise<string> {
  try {
    const text = await res.text();
    try {
      const msg = (JSON.parse(text) as { error?: unknown }).error;
      if (typeof msg === "string" && msg.trim()) return msg;
      return fallback;
    } catch {
      return text ? `HTTP ${res.status}: ${text.slice(0, 200)}` : fallback;
    }
  } catch {
    return fallback;
  }
}

/** Upload one picked/pasted/dropped file. Raw-body POST (no multipart);
 *  the original name rides the query string and is sanitized server-side. */
export async function uploadAttachment(
  slug: string,
  file: File,
): Promise<UploadedAttachment> {
  const url = `/api/v1/projects/${encodeURIComponent(slug)}/uploads?name=${encodeURIComponent(file.name || "upload.bin")}`;
  let res: Response;
  try {
    res = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      headers: {
        "Content-Type": file.type || "application/octet-stream",
        Accept: "application/json",
      },
      body: file,
    });
  } catch (e) {
    throw new Error(
      `network: ${e instanceof Error ? e.message : "connection failed"}`,
    );
  }
  if (res.status === 401) throw new Error("UNAUTHENTICATED");
  if (!res.ok) throw new Error(await errorMessage(res, `upload failed (${res.status})`));
  return (await res.json()) as UploadedAttachment;
}
