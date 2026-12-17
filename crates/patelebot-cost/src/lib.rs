//! Pricing, reported-cost resolution, and budget caps.
//!
//! One pricing surface (`UnifiedTokenUsage` + `resolve_turn_cost`) and one
//! budget shape (`Budgets`). The crate has **no dependency on
//! `patelebot-core`** — `classify()` takes primitives, not `ProjectState`
//! — so the dep graph runs strictly cost → core, never the reverse.
//!
//! ## Layout
//!
//! - `pricing` — `UnifiedTokenUsage`, `Vendor`, `resolve_turn_cost`. Pi
//!   has no static rate table: cost is the vendor-reported USD when
//!   present, honestly "—" otherwise.
//! - `level` — `CostLevel` + `classify(cost, soft, hard)` for the F84
//!   budget-cap watchdog.
//! - `budget` — cost / spawn caps. Workflows can opt into a split via
//!   `WorkflowSpec::budgets_v060`.

pub mod budget;
pub mod level;
pub mod pricing;

pub use budget::{
    append_budget_ledger_row, append_budget_sample, budget_ledger_path, load_budget_ledger,
    sum_advise_today, sum_advise_today_by_vendor, AdviseBudgetLedger, BudgetCap, BudgetLedgerError,
    BudgetSample, Budgets, APPROX_COST_PER_CALL_USD, DEFAULT_ADVISE_BUDGET_USD_24H,
};
pub use level::{classify, CostLevel, COST_MID_WARN_USD};
pub use pricing::{
    estimate_cost, pricing_schema_version, pricing_schema_version_for, resolve_turn_cost,
    UnifiedTokenUsage, Vendor,
};
