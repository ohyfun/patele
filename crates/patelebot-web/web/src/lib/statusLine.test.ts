// Pure statusline formatter tests (no fetch / no DOM).

import { describe, expect, it } from "vitest";

import { contextPct, formatContext, formatTurnStatus, humanizeTokens, formatElapsed } from "./statusLine";

describe("humanizeTokens", () => {
  it("renders whole millions as <n>M and everything ≥1000 as <n>k", () => {
    expect(humanizeTokens(1_000_000)).toBe("1M");
    expect(humanizeTokens(200_000)).toBe("200k");
    expect(humanizeTokens(188_000)).toBe("188k");
    expect(humanizeTokens(1500)).toBe("2k"); // rounded
  });

  it("keeps a sub-1000 count raw and clamps non-positive / non-finite to 0", () => {
    expect(humanizeTokens(512)).toBe("512");
    expect(humanizeTokens(0)).toBe("0");
    expect(humanizeTokens(-1)).toBe("0");
    expect(humanizeTokens(Number.NaN)).toBe("0");
  });

  it("uses the k-form for a non-whole number of millions", () => {
    // 1.5M is not a whole million → falls to the k branch.
    expect(humanizeTokens(1_500_000)).toBe("1500k");
  });
});

describe("formatContext", () => {
  it("renders `ctx used / window (pct%)` with a rounded pct", () => {
    expect(
      formatContext({ used_tokens: 188_000, window_tokens: 1_000_000, pct: 18.8 }),
    ).toBe("ctx 188k / 1M (19%)");
  });

  it("handles a 200k window", () => {
    expect(
      formatContext({ used_tokens: 100_000, window_tokens: 200_000, pct: 50 }),
    ).toBe("ctx 100k / 200k (50%)");
  });

  // A known window with no reported occupancy (a just-resumed ACP session)
  // must read as unknown — rendering it as `0 (0%)` claims an empty context.
  it("renders a dash when occupancy is unknown", () => {
    expect(
      formatContext({ used_tokens: null, window_tokens: 500_000, pct: null }),
    ).toBe("ctx — / 500k (usage unknown)");
    expect(
      formatContext({ used_tokens: null, window_tokens: 0, pct: null }),
    ).toBe("ctx —");
  });

  it("renders the used count alone when the window is unknown", () => {
    expect(formatContext({ used_tokens: 5_000, window_tokens: 0, pct: null })).toBe(
      "ctx 5k (window unknown)",
    );
  });
});

describe("formatTurnStatus", () => {
  it("renders turn and context only — model and ledger never repeat in the footer", () => {
    expect(
      formatTurnStatus({
        model: "gpt-5.3-codex",
        context: { used_tokens: 85, window_tokens: 100, pct: 85 },
        turn: 7,
        cost_usd: 0.42,
        tokens_total: 22_008_310,
      }),
    ).toEqual({ text: "turn 7 · ctx 85%⚠", warn: true });
  });

  it("derives context percentage from serialized token counts", () => {
    expect(
      formatTurnStatus({
        context: { used_tokens: 19, window_tokens: 100 },
        turn: 1,
      }),
    ).toEqual({ text: "turn 1 · ctx 19%", warn: false });
    expect(contextPct({ used_tokens: 19, window_tokens: 100 })).toBe(19);
  });

  it("omits unknown context and renders nothing without a status", () => {
    expect(formatTurnStatus({ turn: 2, tokens_total: 12_345 })).toEqual({ text: "turn 2", warn: false });
    expect(formatTurnStatus()).toBeNull();
  });
});

describe("formatElapsed (GitHub #186 B)", () => {
  it("renders m:ss under an hour and h:mm:ss past it", () => {
    expect(formatElapsed(0)).toBe("0:00");
    expect(formatElapsed(59_999)).toBe("0:59");
    expect(formatElapsed(754_000)).toBe("12:34");
    expect(formatElapsed(3_600_000 + 5_000)).toBe("1:00:05");
    expect(formatElapsed(-10)).toBe("0:00");
    expect(formatElapsed(Number.NaN)).toBe("0:00");
  });
});
