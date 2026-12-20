import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

vi.hoisted(() => {
  // The interceptor talks to `window` (fetch + events); the unit env is node.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const g = globalThis as any;
  if (typeof g.window === "undefined") {
    const listeners = new Map<string, Set<EventListener>>();
    g.window = {
      addEventListener: (type: string, fn: EventListener) => {
        const set = listeners.get(type) ?? new Set<EventListener>();
        set.add(fn);
        listeners.set(type, set);
      },
      removeEventListener: (type: string, fn: EventListener) => {
        listeners.get(type)?.delete(fn);
      },
      dispatchEvent: (event: Event) => {
        for (const fn of listeners.get(event.type) ?? []) fn(event);
        return true;
      },
      fetch: (...args: unknown[]) => (globalThis.fetch as unknown as (...a: unknown[]) => unknown)(...args),
      location: { origin: "http://localhost" },
    };
  }
  if (typeof g.CustomEvent === "undefined") {
    g.CustomEvent = class CustomEvent extends Event {
      constructor(type: string) {
        super(type);
      }
    };
  }
});
import {
  AUTH_REQUIRED_EVENT,
  installFetchErrorToasts,
  requestIsBackground,
  resetAuthRequired,
} from "./fetchInterceptor";
import { BACKGROUND_REQUEST_HEADER } from "./backgroundRequest";

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });
}

/** Drive one `fetch` through the installed wrapper and count the events it
 *  produces on `window`. */
async function runFetch(url: string, status: number): Promise<number> {
  let fired = 0;
  const onAuth = () => {
    fired += 1;
  };
  window.addEventListener(AUTH_REQUIRED_EVENT, onAuth);
  const original = globalThis.fetch;
  globalThis.fetch = vi.fn().mockResolvedValue(jsonResponse(status, { error: "x" })) as never;
  installFetchErrorToasts();
  await window.fetch(url);
  globalThis.fetch = original;
  window.removeEventListener(AUTH_REQUIRED_EVENT, onAuth);
  return fired;
}

describe("a 401 becomes ONE auth-required event", () => {
  beforeEach(() => resetAuthRequired());
  afterEach(() => resetAuthRequired());

  it("fires on an /api call", async () => {
    expect(await runFetch("/api/v1/projects", 401)).toBe(1);
    // Deduped: a burst of concurrent 401s produces one sign-in prompt.
    expect(await runFetch("/api/v1/sessions", 401)).toBe(0);
  });

  it("does not fire for the login call itself (that 401 is 'wrong password')", async () => {
    expect(await runFetch("/api/v1/auth/login", 401)).toBe(0);
  });

  it("does not fire for non-API paths or non-401 statuses", async () => {
    expect(await runFetch("/app/", 401)).toBe(0);
    expect(await runFetch("/api/v1/projects", 500)).toBe(0);
  });
});

describe("background refresh classification", () => {
  it("marks only explicit store-owned refreshes as background", () => {
    expect(
      requestIsBackground({ headers: { [BACKGROUND_REQUEST_HEADER]: "1" } }),
    ).toBe(true);
    expect(requestIsBackground({ headers: { Accept: "application/json" } })).toBe(false);
    expect(requestIsBackground(undefined)).toBe(false);
  });
});
