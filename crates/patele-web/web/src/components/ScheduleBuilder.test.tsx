// Schedule-task cron builder: pure expression builder + SSR structure.
import { describe, expect, it, vi } from "vitest";

vi.hoisted(() => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const g = globalThis as any;
  if (typeof g.window === "undefined") {
    g.window = { innerWidth: 1024, addEventListener() {}, removeEventListener() {} };
  }
  if (typeof g.localStorage === "undefined") {
    g.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
  }
});

import { renderToString } from "react-dom/server";
import ScheduleBuilder, { buildCronExpression } from "./ScheduleBuilder";

describe("buildCronExpression (friendly schedule picker)", () => {
  it("builds daily / weekly / monthly / custom standard cron", () => {
    expect(
      buildCronExpression({
        frequency: "daily",
        hour: 9,
        minute: 30,
        weekdays: [],
        monthDays: [],
        customCron: "",
      }),
    ).toEqual({ cron: "30 9 * * *", error: null });

    expect(
      buildCronExpression({
        frequency: "weekly",
        hour: 8,
        minute: 0,
        weekdays: [5, 1, 3],
        monthDays: [],
        customCron: "",
      }),
    ).toEqual({ cron: "0 8 * * 1,3,5", error: null });

    expect(
      buildCronExpression({
        frequency: "monthly",
        hour: 7,
        minute: 15,
        weekdays: [],
        monthDays: [15, 1],
        customCron: "",
      }),
    ).toEqual({ cron: "15 7 1,15 * *", error: null });

    expect(
      buildCronExpression({
        frequency: "custom",
        hour: 0,
        minute: 0,
        weekdays: [],
        monthDays: [],
        customCron: "*/5 * * * *",
      }),
    ).toEqual({ cron: "*/5 * * * *", error: null });
  });

  it("flags empty day selections and empty custom expressions", () => {
    expect(
      buildCronExpression({
        frequency: "weekly",
        hour: 9,
        minute: 0,
        weekdays: [],
        monthDays: [],
        customCron: "",
      }).error,
    ).toBe("days");
    expect(
      buildCronExpression({
        frequency: "monthly",
        hour: 9,
        minute: 0,
        weekdays: [],
        monthDays: [],
        customCron: "",
      }).error,
    ).toBe("days");
    expect(
      buildCronExpression({
        frequency: "custom",
        hour: 9,
        minute: 0,
        weekdays: [],
        monthDays: [],
        customCron: "  ",
      }).error,
    ).toBe("empty");
  });
});

describe("ScheduleBuilder SSR", () => {
  it("renders modes, time pickers and the generated expression", () => {
    globalThis.fetch = vi.fn().mockReturnValue(new Promise(() => {}));
    const html = renderToString(<ScheduleBuilder lang="zh" onChange={() => {}} />);
    expect(html).toContain('data-testid="cron-builder"');
    expect(html).toContain('data-testid="cron-mode-daily"');
    expect(html).toContain('data-testid="cron-mode-weekly"');
    expect(html).toContain('data-testid="cron-mode-monthly"');
    expect(html).toContain('data-testid="cron-hour"');
    expect(html).toContain('data-testid="cron-minute"');
    expect(html).toContain('data-testid="cron-expression"');
  });
});
