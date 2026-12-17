//! Pricing surface for the pi harness — vendor-reported cost only.
//!
//! Pi ships no static rate table: a turn's dollar cost comes from the
//! vendor's own reported USD figure (`reported_cost_usd`) when it reports
//! one (> 0), and is honestly "—" (`None`) otherwise. Token counters are
//! still unified in [`UnifiedTokenUsage`] so usage surfaces (progress
//! bridge, turns mirror, statusline) keep working across turns.
//!
//! ## Determinism (no silent fallback)
//!
//! A cost is returned only when the vendor actually reported one. There is
//! no estimated-from-tokens path: an absent / zero reported cost is
//! exposed as `None` (the caller renders "—" / excludes it from sums)
//! rather than being billed at some invented rate.

use serde::{Deserialize, Serialize};

/// Vendor discriminator. Defined here (not in `patelebot-core::harness`)
/// so this crate has zero `patelebot-core` deps; `patelebot-core` re-exports
/// `patelebot_cost::Vendor` from its `lib.rs` for downstream callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Vendor {
    /// Pi RPC — no static price table; cost is vendor-reported USD only.
    Pi,
}

impl Vendor {
    /// Every user-reachable pricing vendor. This list feeds budget iteration.
    pub const ALL: &'static [Vendor] = &[Vendor::Pi];
}

/// Unified token-usage shape — one bucket per counter kind.
///
/// The `serde(alias = ...)` on `cached_input_tokens` accepts the older
/// `cache_read_input_tokens` wire spelling so raw usage blobs from either
/// era deserialise without a caller-side shim.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct UnifiedTokenUsage {
    #[serde(default)]
    pub input_tokens: u64,
    /// Cached prompt tokens (the wire may spell this
    /// `cache_read_input_tokens`; the alias keeps both readable).
    #[serde(default, alias = "cache_read_input_tokens")]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Ephemeral cache *write* tokens, when the wire reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// Hidden chain-of-thought tokens, when the wire reports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_output_tokens: Option<u64>,
    /// Vendor-reported USD for this turn. When set (and > 0) it is the
    /// turn's cost; zero/missing means "—" — never fall back to a guess.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_cost_usd: Option<f64>,
}

impl UnifiedTokenUsage {
    /// Sum every bucket — used as a quick "any usage at all?" check.
    pub fn total(&self) -> u64 {
        self.input_tokens
            + self.cached_input_tokens
            + self.output_tokens
            + self.cache_creation_input_tokens.unwrap_or(0)
            + self.reasoning_output_tokens.unwrap_or(0)
    }
}

/// The turn's cost: the vendor-reported USD when it reported a positive
/// figure, otherwise `None` (pi has no static table to fall back to).
pub fn resolve_turn_cost(usage: &UnifiedTokenUsage, _vendor: Vendor, _model: &str) -> Option<f64> {
    usage.reported_cost_usd.filter(|c| *c > 0.0)
}

/// Pi has no static price table — there is nothing to estimate from
/// tokens. Kept as an explicit `None` so callers that still ask get an
/// honest "unpriced" instead of a compiled-away surprise.
pub fn estimate_cost(_usage: &UnifiedTokenUsage, _vendor: Vendor, _model: &str) -> Option<f64> {
    None
}

/// No embedded rate table exists, so there is no schema version to report.
pub fn pricing_schema_version() -> &'static str {
    ""
}

/// Per-vendor `schema_version`; pi has no table, so always `"n/a"`.
pub fn pricing_schema_version_for(_vendor: Vendor) -> &'static str {
    "n/a"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_cost_is_always_none_for_pi() {
        let usage = UnifiedTokenUsage {
            input_tokens: 1_000_000,
            output_tokens: 500_000,
            ..Default::default()
        };
        assert_eq!(estimate_cost(&usage, Vendor::Pi, "pi-model"), None);
    }

    #[test]
    fn resolve_turn_cost_prefers_reported_usd() {
        let usage = UnifiedTokenUsage {
            input_tokens: 100,
            reported_cost_usd: Some(0.25),
            ..Default::default()
        };
        assert_eq!(
            resolve_turn_cost(&usage, Vendor::Pi, "pi-model"),
            Some(0.25)
        );
    }

    #[test]
    fn resolve_turn_cost_zero_or_absent_report_is_unpriced() {
        let zero = UnifiedTokenUsage {
            input_tokens: 100,
            reported_cost_usd: Some(0.0),
            ..Default::default()
        };
        assert_eq!(resolve_turn_cost(&zero, Vendor::Pi, "pi-model"), None);
        let absent = UnifiedTokenUsage {
            input_tokens: 100,
            ..Default::default()
        };
        assert_eq!(resolve_turn_cost(&absent, Vendor::Pi, "pi-model"), None);
    }

    #[test]
    fn unified_token_usage_round_trips_through_serde_json() {
        let usage = UnifiedTokenUsage {
            input_tokens: 11,
            cached_input_tokens: 22,
            output_tokens: 33,
            cache_creation_input_tokens: Some(44),
            reasoning_output_tokens: Some(55),
            reported_cost_usd: Some(0.125),
        };
        let json = serde_json::to_string(&usage).unwrap();
        let back: UnifiedTokenUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.input_tokens, 11);
        assert_eq!(back.cached_input_tokens, 22);
        assert_eq!(back.output_tokens, 33);
        assert_eq!(back.cache_creation_input_tokens, Some(44));
        assert_eq!(back.reasoning_output_tokens, Some(55));
        assert_eq!(back.reported_cost_usd, Some(0.125));
    }

    #[test]
    fn unified_token_usage_accepts_the_cache_read_alias() {
        let usage: UnifiedTokenUsage =
            serde_json::from_str(r#"{"cache_read_input_tokens": 7}"#).unwrap();
        assert_eq!(usage.cached_input_tokens, 7);
    }

    #[test]
    fn unified_token_usage_total_sums_every_bucket() {
        let usage = UnifiedTokenUsage {
            input_tokens: 1,
            cached_input_tokens: 2,
            output_tokens: 3,
            cache_creation_input_tokens: Some(4),
            reasoning_output_tokens: Some(5),
            reported_cost_usd: Some(9.99),
        };
        assert_eq!(usage.total(), 15);
    }

    #[test]
    fn pricing_surface_reports_no_table() {
        assert_eq!(pricing_schema_version(), "");
        assert_eq!(pricing_schema_version_for(Vendor::Pi), "n/a");
    }
}
