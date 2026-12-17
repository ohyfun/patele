// Pure (dependency-free, node-testable) cost/budget formatting helpers shared
// by the Status view, cost pill, and status line.

/** Format a USD amount as `$X.XX` (2dp). Negative / NaN clamp to `$0.00`. */
export function formatUsd(usd: number): string {
  const v = Number.isFinite(usd) && usd > 0 ? usd : 0;
  return `$${v.toFixed(2)}`;
}

/** The cost-pill / cost-card label: `$cost / $cap` when a cap is set, else just
 *  `$cost`. `null` cap (no budget configured) → no denominator. */
export function formatCostBudget(costUsd: number, capUsd: number | null): string {
  if (capUsd === null || !Number.isFinite(capUsd) || capUsd <= 0) {
    return formatUsd(costUsd);
  }
  return `${formatUsd(costUsd)} / ${formatUsd(capUsd)}`;
}

/** Fraction of the 24h budget consumed (0..∞), or `null` when no cap is set. */
export function budgetFraction(costUsd: number, capUsd: number | null): number | null {
  if (capUsd === null || !Number.isFinite(capUsd) || capUsd <= 0) return null;
  const cost = Number.isFinite(costUsd) && costUsd > 0 ? costUsd : 0;
  return cost / capUsd;
}

/** Severity of the current spend against the 24h budget, for color + warnings. */
export type BudgetSeverity = "ok" | "warn" | "over";
export const BUDGET_WARN_FRACTION = 0.75;
export function budgetSeverity(costUsd: number, capUsd: number | null): BudgetSeverity {
  const frac = budgetFraction(costUsd, capUsd);
  if (frac === null) return "ok";
  if (frac >= 1) return "over";
  if (frac >= BUDGET_WARN_FRACTION) return "warn";
  return "ok";
}

/** A per-vendor cost split sorted by descending spend, each formatted
 *  `vendor $X.XX` (pi-only today: a single `pi $1.62`; entries join with
 *  " · "). Zero-only / empty maps yield `[]`. */
export function vendorCostSplit(byVendor: Record<string, number>): string[] {
  return Object.entries(byVendor)
    .filter(([, usd]) => Number.isFinite(usd) && usd > 0)
    .sort((a, b) => b[1] - a[1])
    .map(([vendor, usd]) => `${vendor} ${formatUsd(usd)}`);
}
