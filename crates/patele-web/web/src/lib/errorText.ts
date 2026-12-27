// Condense a provider/vendor error payload for display in a chat bubble.
//
// Mirrors `crates/patele-harness/src/execution/error_text.rs`: new turns are
// condensed server-side before they reach `turns.jsonl`, but rows already
// stored (or written by an older daemon / the Pi CLI) can still carry a full
// JSON object or an HTML error page. This keeps those bubbles to one short,
// readable line instead of filling the screen.

export const ERROR_SUMMARY_MAX_CHARS = 240;

/** Does this assistant text look like a raw provider error payload rather
 *  than normal prose? Deliberately narrow so ordinary answers are untouched. */
export function looksLikeProviderError(content: string): boolean {
  const text = content.trim();
  if (!text) return false;
  if (/^[A-Za-z][\w .-]{0,31}(?: API)? error \(\d{3}\)\s*:/i.test(text)) return true;
  if (/^(?:Error:\s*)?HTTP \d{3}\b/i.test(text)) return true;
  if (/"type"\s*:\s*"[a-z_]*error"/i.test(text)) return true;
  if (/^<(?:!doctype\s+html|html)\b/i.test(text)) return true;
  if (text.length > 120 && /^[<{[]/.test(text) && /error/i.test(text)) return true;
  return false;
}

function collapseWhitespace(text: string): string {
  return text.split(/\s+/).filter(Boolean).join(" ");
}

function stripMarkup(text: string): string {
  return collapseWhitespace(
    text
      .replace(/<[^>]*>/g, " ")
      .replace(/&amp;/g, "&")
      .replace(/&lt;/g, "<")
      .replace(/&gt;/g, ">")
      .replace(/&quot;/g, '"')
      .replace(/&#39;|&#x27;/g, "'")
      .replace(/&nbsp;/g, " "),
  );
}

function stripProviderNoise(message: string): string {
  let text = message.trim();
  for (;;) {
    const lower = text.toLowerCase();
    if (lower.startsWith("error from provider")) {
      const colon = text.indexOf(":");
      if (colon > 0) {
        text = text.slice(colon + 1).trim();
        continue;
      }
    }
    if (lower.startsWith("upstream request failed")) {
      const colon = text.indexOf(":");
      if (colon > 0) {
        let after = text.slice(colon + 1).trim();
        if (after.startsWith("[")) {
          const close = after.indexOf("]");
          if (close > 0) after = after.slice(close + 1).trim();
        }
        if (after) {
          text = after;
          continue;
        }
      }
    }
    break;
  }
  return text;
}

function capChars(text: string, max: number): string {
  const chars = Array.from(text);
  if (chars.length <= max) return text;
  return chars.slice(0, max - 1).join("") + "…";
}

function findStatus(text: string): number | null {
  const match = /\b(4\d\d|5\d\d)\b/.exec(text);
  return match ? Number(match[1]) : null;
}

/** Condense a raw error payload into one short line. */
export function condenseErrorText(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return "";
  let payload = trimmed;
  let provider: string | null = null;
  let status: number | null = null;

  const prefixMatch =
    /^([A-Za-z][\w .-]{0,31}?)(?: API)? error \((\d{3})\)\s*:\s*/i.exec(trimmed) ??
    /^(HTTP|Status)\s+(\d{3})\s*:?\s*/i.exec(trimmed);
  if (prefixMatch) {
    const label = (prefixMatch[1] ?? "").trim();
    provider = /^(http|status|error)$/i.test(label) ? null : label;
    status = Number(prefixMatch[2]);
    payload = trimmed.slice(prefixMatch[0].length);
  }

  let message: string | null = null;
  let errorType: string | null = null;
  const jsonStart = payload.indexOf("{");
  if (jsonStart >= 0 && payload.lastIndexOf("}") > jsonStart) {
    try {
      const parsed = JSON.parse(payload.slice(jsonStart, payload.lastIndexOf("}") + 1)) as unknown;
      if (typeof parsed === "string") {
        message = parsed;
      } else if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        const obj = parsed as Record<string, unknown>;
        const nestedError =
          obj.error && typeof obj.error === "object"
            ? (obj.error as Record<string, unknown>)
            : null;
        const candidates = [
          obj.message,
          nestedError?.message,
          obj.error_description,
          obj.detail,
          typeof obj.error === "string" ? obj.error : undefined,
        ];
        for (const candidate of candidates) {
          if (typeof candidate === "string" && candidate.trim()) {
            message = candidate;
            break;
          }
        }
        const typeCandidate =
          obj.type ?? nestedError?.type ?? (typeof obj.code === "string" ? obj.code : undefined);
        if (typeof typeCandidate === "string") errorType = typeCandidate;
        if (status === null) {
          const rawStatus = obj.status ?? obj.status_code ?? obj.statusCode;
          const parsedStatus =
            typeof rawStatus === "number" ? rawStatus : typeof rawStatus === "string" ? Number(rawStatus) : NaN;
          if (parsedStatus >= 400 && parsedStatus <= 599) status = parsedStatus;
        }
      }
    } catch {
      message = stripMarkup(payload.slice(jsonStart));
    }
  } else if (/<[a-z!/]/i.test(payload)) {
    message = stripMarkup(payload);
  } else {
    message = payload.replace(/\s+/g, " ").trim();
  }

  let normalized = stripProviderNoise(message ?? "");
  if (!normalized) normalized = errorType ?? "";
  if (status === null) status = findStatus(trimmed);

  let out = "";
  if (provider) out += `${provider} `;
  if (status !== null) {
    out += String(status);
    if (normalized) out += ": ";
  } else if (out && normalized) {
    out += ": ";
  }
  out += normalized;
  out = out.trim();
  if (!out) return capChars(collapseWhitespace(trimmed), ERROR_SUMMARY_MAX_CHARS);
  return capChars(out, ERROR_SUMMARY_MAX_CHARS);
}

/** Text to render in an assistant bubble: a provider error payload is
 *  condensed, ordinary prose is returned untouched. */
export function displayAssistantContent(content: string): string {
  return looksLikeProviderError(content) ? condenseErrorText(content) : content;
}
