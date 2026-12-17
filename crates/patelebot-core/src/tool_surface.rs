//! Compatibility no-op: the legacy tool-surface bootstrap guard no longer
//! controls any patelebot behavior (project creation writes no vendor
//! configuration files). Kept so existing test callers compile.

/// No-op retained for tests that used to disable the removed Pi
/// tool-surface bootstrap.
pub fn disable_tool_surface_bootstrap_for_tests() {}
