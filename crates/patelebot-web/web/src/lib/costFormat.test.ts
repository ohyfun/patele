// Pure cost/budget formatter tests (no fetch / no DOM).

import { describe, expect, it } from "vitest";

import {
  budgetFraction,
  BUDGET_WARN_FRACTION,
  budgetSeverity,
  formatCostBudget,
  formatUsd,
  vendorCostSplit,
} from "./costFormat";

describe("formatUsd / formatCostBudget", () => {
  it("formats positive amounts and clamps bad input", () => {
    expect(formatUsd(1.234)).toBe("$1.23");
    expect(formatUsd(-4)).toBe("$0.00");
    expect(formatUsd(Number.NaN)).toBe("$0.00");
  });

  it("shows a denominator only for a positive cap", () => {
    expect(formatCostBudget(1.2, 5)).toBe("$1.20 / $5.00");
    expect(formatCostBudget(1.2, null)).toBe("$1.20");
    expect(formatCostBudget(1.2, 0)).toBe("$1.20");
  });
});

describe("budgetFraction / budgetSeverity", () => {
  it("returns null fraction without a cap and classifies ok/warn/over", () => {
    expect(budgetFraction(3, null)).toBeNull();
    expect(budgetFraction(3, 4)).toBe(0.75);
    expect(budgetSeverity(10, null)).toBe("ok");
    expect(budgetSeverity(7.5, 10)).toBe("warn");
    expect(budgetSeverity(11, 10)).toBe("over");
    expect(BUDGET_WARN_FRACTION).toBe(0.75);
  });
});

describe("vendorCostSplit", () => {
  it("sorts descending and drops zero/NaN entries", () => {
    expect(vendorCostSplit({ pi: 1.62, other: 3, zero: 0, bad: NaN })).toEqual([
      "other $3.00",
      "pi $1.62",
    ]);
    expect(vendorCostSplit({})).toEqual([]);
  });
});
