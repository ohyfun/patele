// Settings → 控制台 pure state helpers: bounded 10,000-line window + event fold.

import { describe, expect, it } from "vitest";

import {
  CONSOLE_MAX_LINES,
  applyConsoleEvent,
  outputLineCount,
  parseConsoleEntry,
  parseConsoleSnapshot,
  trimConsoleEntries,
  type ConsoleEntry,
} from "./consoleApi";

function entry(id: string, output: string): ConsoleEntry {
  return {
    id,
    command: `cmd ${id}`,
    output,
    exit_code: 0,
    status: "done",
    started_at: "2026-01-01T00:00:00Z",
    finished_at: "2026-01-01T00:00:01Z",
  };
}

describe("console bounded window", () => {
  it("counts lines including an unterminated trailing line", () => {
    expect(outputLineCount("")).toBe(0);
    expect(outputLineCount("a\n")).toBe(1);
    expect(outputLineCount("a\nb")).toBe(2);
    expect(outputLineCount("a\n\n")).toBe(2);
  });

  it("trims oldest entries first and keeps ≤ max lines", () => {
    const entries = [entry("c1", "1\n2\n"), entry("c2", "3\n4\n"), entry("c3", "5\n6\n")];
    const trimmed = trimConsoleEntries(entries, 5);
    const total = trimmed.reduce((sum, e) => sum + outputLineCount(e.output), 0);
    expect(total).toBeLessThanOrEqual(5);
    expect(trimmed[trimmed.length - 1]!.id).toBe("c3");
    expect(trimmed.some((e) => e.id === "c1")).toBe(false);
  });

  it("keeps the newest lines of a single oversized entry", () => {
    const huge = entry("c1", "l1\nl2\nl3\nl4\nl5\nl6\n");
    const trimmed = trimConsoleEntries([huge], 3);
    expect(outputLineCount(trimmed[0]!.output)).toBe(3);
    expect(trimmed[0]!.output).toBe("l4\nl5\nl6\n");
  });

  it("folds snapshot / start / output / done / cleared like the server", () => {
    let entries: ConsoleEntry[] = [];
    entries = applyConsoleEvent(entries, {
      type: "snapshot",
      snapshot: { entries: [entry("c1", "old\n")] },
    });
    expect(entries.map((e) => e.id)).toEqual(["c1"]);

    const running: ConsoleEntry = {
      ...entry("c2", ""),
      status: "running",
      exit_code: null,
      finished_at: null,
    };
    entries = applyConsoleEvent(entries, { type: "start", entry: running });
    expect(entries.map((e) => e.id)).toEqual(["c1", "c2"]);

    entries = applyConsoleEvent(entries, { type: "output", id: "c2", chunk: "hel" });
    entries = applyConsoleEvent(entries, { type: "output", id: "c2", chunk: "lo\n" });
    expect(entries[1]!.output).toBe("hello\n");
    expect(entries[1]!.status).toBe("running");

    entries = applyConsoleEvent(entries, {
      type: "done",
      entry: { ...running, output: "hello\n", status: "done", exit_code: 0 },
    });
    expect(entries[1]!.status).toBe("done");
    expect(entries[1]!.exit_code).toBe(0);

    entries = applyConsoleEvent(entries, { type: "cleared" });
    expect(entries).toEqual([]);
  });

  it("applies the cap while streaming output", () => {
    const lines = Array.from({ length: CONSOLE_MAX_LINES + 5 }, (_, i) => `l${i + 1}`).join("\n") + "\n";
    const entries: ConsoleEntry[] = [
      { ...entry("c1", ""), status: "running" },
    ];
    const next = applyConsoleEvent(entries, { type: "output", id: "c1", chunk: lines });
    expect(outputLineCount(next[0]!.output)).toBeLessThanOrEqual(CONSOLE_MAX_LINES);
    expect(next[0]!.output.endsWith(`l${CONSOLE_MAX_LINES + 5}\n`)).toBe(true);
    expect(next[0]!.output).not.toContain("\nl1\n");
  });

  it("parses entries + snapshots defensively", () => {
    const parsed = parseConsoleEntry(
      JSON.stringify({
        id: "c1",
        command: "pwd",
        output: "/tmp\n",
        exit_code: 0,
        status: "done",
        started_at: "t",
      }),
    );
    expect(parsed).toMatchObject({ id: "c1", command: "pwd", exit_code: 0, status: "done" });
    expect(parseConsoleEntry("not-json")).toBeNull();
    const snapshot = parseConsoleSnapshot(
      JSON.stringify({
        entries: [{ id: "c1", command: "pwd", output: "x", status: "done" }, { bad: true }],
        user: "f",
        shell: "bash",
      }),
    );
    expect(snapshot?.entries).toHaveLength(1);
    expect(snapshot?.user).toBe("f");
    expect(parseConsoleSnapshot("null")).toBeNull();
  });


  it("keeps live output flowing even when a legacy snapshot had duplicate ids", () => {
    // Persisted history from older daemons reused ids after a restart.
    const snap = applyConsoleEvent([], {
      type: "snapshot",
      snapshot: { entries: [entry("c-1", "old\n"), entry("c-2", "mid\n"), entry("c-1", "latest\n")] },
    });
    expect(snap.map((e) => e.id)).toEqual(["c-2", "c-1"]);
    expect(snap[1]!.output).toBe("latest\n");

    // A raw duplicate array still targets the LAST matching entry.
    const raw = [entry("c-9", "old\n"), entry("c-9", "new\n")];
    const next = applyConsoleEvent(raw, { type: "output", id: "c-9", chunk: "more\n" });
    expect(next[0]!.output).toBe("old\n");
    expect(next[1]!.output).toBe("new\nmore\n");
  });
});
