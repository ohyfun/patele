//! MCP tool group enum + `PATELE_DISABLE_TOOLS` env filter.
//!
//! Canonical implementation lives in [`patele_im::mcp::groups`]. This module
//! re-exports the pieces doctor still imports via `crate::mcp_tool_groups`.

pub use patele_im::mcp::{group_for_tool, STUB_TOOLS};
