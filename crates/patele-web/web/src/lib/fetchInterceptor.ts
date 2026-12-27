// Global fetch error surface: 5xx and network failures become toasts, and a 401
// on any `/api/*` call (other than the login call itself) means the session is
// gone — one event, so the shell can show the login form.

import { reportError } from "./toastBus";
import { BACKGROUND_REQUEST_HEADER } from "./backgroundRequest";

export const LANGUAGE_HEADER = "X-Patele-Lang";

/** Current UI language from the persisted settings (defaults to zh). */
function currentLanguage(): "zh" | "en" {
  try {
    const raw = localStorage.getItem("aoe-web-settings");
    if (raw) {
      const parsed = JSON.parse(raw) as { language?: unknown };
      if (parsed.language === "en") return "en";
    }
  } catch {
    /* storage unavailable → default */
  }
  return "zh";
}

function withLanguageHeader(
  input: RequestInfo | URL,
  init: RequestInit | undefined,
): RequestInit {
  const base =
    typeof input === "object" && "headers" in input && input.headers
      ? input.headers
      : undefined;
  const headers = new Headers(init?.headers ?? base);
  if (!headers.has(LANGUAGE_HEADER)) headers.set(LANGUAGE_HEADER, currentLanguage());
  return { ...(init ?? {}), headers };
}

/** Dispatched on `window` when a `/api/*` call comes back 401 — the session is
 *  gone (restart with a cleared store, revoked login, …). App.tsx listens and
 *  swaps the shell for the login form. */
export const AUTH_REQUIRED_EVENT = "patele:auth-required";

/** Path of the login call: its 401 means "wrong password", which belongs in the
 *  form, not in a global re-login sweep. */
const LOGIN_PATH = "/api/v1/auth/login";

/**
 * Install a global fetch wrapper that:
 * 1. Reports 5xx and network failures as toasts (4xx stays silent: many
 *    endpoints use it for ordinary validation).
 * 2. Turns a 401 on any OTHER `/api/*` call into ONE `AUTH_REQUIRED_EVENT`, so
 *    the shell can show the login form instead of a half-broken screen.
 *
 * There is no token to inject: the browser login is an HttpOnly session cookie,
 * which `credentials: "same-origin"` (set by the API helpers) carries on its own.
 *
 * Safe to call multiple times; only the first call installs the wrapper.
 */
export function installFetchErrorToasts(): void {
  if ((window as unknown as { __aoeFetchPatched?: boolean }).__aoeFetchPatched) {
    return;
  }
  (window as unknown as { __aoeFetchPatched?: boolean }).__aoeFetchPatched = true;

  const original = window.fetch.bind(window);

  window.fetch = async (input, init) => {
    const rawUrl =
      typeof input === "string"
        ? input
        : input instanceof URL
          ? input.toString()
          : input.url;
    const path = toPath(rawUrl);
    const isApi = path.startsWith("/api/");
    // SSE streams (createAuthedEventSource) retry with backoff and surface
    // their own lastError — toasting every 5xx/network blip on reconnect
    // would spam the user.
    const isEventStream = acceptIsEventStream(init);
    const isBackground = requestIsBackground(init);

    const requestInit = isApi ? withLanguageHeader(input, init) : init;

    try {
      const res = await original(input, requestInit);
      if (res.status === 401 && isApi && path !== LOGIN_PATH) {
        handleAuthRequired();
      }
      if (isApi && res.status >= 500 && !isEventStream && !isBackground) {
        reportError(`Server error ${res.status} from ${path}`);
      }
      return res;
    } catch (err) {
      // Ignore aborts (triggered by deliberate cleanup).
      if (
        err instanceof DOMException &&
        (err.name === "AbortError" || err.name === "TimeoutError")
      ) {
        throw err;
      }
      if (isApi && !isEventStream && !isBackground) {
        reportError(`Network error contacting ${path}. Check your connection.`);
      }
      throw err;
    }
  };
}

/** Background stores own their error UI and retry cadence. Suppressing their
 * automatic-request toasts keeps a struggling daemon from producing one toast
 * per fan-out request; explicit user actions remain noisy. */
export function requestIsBackground(init: RequestInit | undefined): boolean {
  if (!init?.headers) return false;
  return new Headers(init.headers).get(BACKGROUND_REQUEST_HEADER) === "1";
}

/** True when the request asks for an SSE body (`Accept: text/event-stream`). */
function acceptIsEventStream(init: RequestInit | undefined): boolean {
  if (!init?.headers) return false;
  const headers = new Headers(init.headers);
  const accept = headers.get("Accept") ?? headers.get("accept") ?? "";
  return accept.includes("text/event-stream");
}

// Dedupe so a burst of concurrent 401s produces one event.
let authRequiredDispatched = false;
function handleAuthRequired(): void {
  if (authRequiredDispatched) return;
  authRequiredDispatched = true;
  window.dispatchEvent(new CustomEvent(AUTH_REQUIRED_EVENT));
}

/** Reset the dedup flag after a successful login, so a LATER 401 is caught. */
export function resetAuthRequired(): void {
  authRequiredDispatched = false;
}

/** Normalize any fetch input to a pathname so `/api/` checks work regardless
 *  of whether the caller passed a string, URL, or Request. */
function toPath(url: string): string {
  if (url.startsWith("/")) return url;
  try {
    return new URL(url, window.location.origin).pathname;
  } catch {
    return url;
  }
}
