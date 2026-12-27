import { describe, expect, it } from "vitest";

import {
  condenseErrorText,
  displayAssistantContent,
  looksLikeProviderError,
} from "./errorText";

describe("provider error condensing", () => {
  it("turns a 429 JSON blob into one short line", () => {
    const raw =
      'OpenAI API error (429): {"param":null,"code":"rate_limit_exceeded","type":"rate_limit_error","message":"Error from provider (Console): Upstream request failed: [rate_limit_exceeded] Rate limit exceeded. Please retry after a brief wait."}';
    expect(looksLikeProviderError(raw)).toBe(true);
    expect(way(raw)).toBe("OpenAI 429: Rate limit exceeded. Please retry after a brief wait.");
  });

  it("extracts nested error messages", () => {
    expect(
      condenseErrorText('{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}'),
    ).toBe("Overloaded");
    expect(condenseErrorText("HTTP 503: {\"code\":\"service_unavailable\"}")).toBe(
      "503: service_unavailable",
    );
  });

  it("strips HTML error pages and caps long payloads", () => {
    const html = "<!doctype html><html><body><h1>502 Bad Gateway</h1><p>Cloudflare</p></body></html>";
    expect(looksLikeProviderError(html)).toBe(true);
    const out = condenseErrorText(html);
    expect(out).not.toContain("<");
    expect(out).toContain("502 Bad Gateway");
    expect(condenseErrorText("x".repeat(1000)).length).toBeLessThanOrEqual(240);
  });

  it("never touches ordinary assistant prose", () => {
    expect(way("我已经把 429 的处理改好了，请看一下 diff。")).toBe("我已经把 429 的处理改好了，请看一下 diff。");
    expect(way("Connection error.")).toBe("Connection error.");
    expect(looksLikeProviderError("I fixed the 429 rate-limit retry logic.")).toBe(false);
  });
});

function way(content: string): string {
  return displayAssistantContent(content);
}
