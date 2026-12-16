//! Model Context Protocol (MCP) registry, stdio/HTTP client, and tool discovery.
//!
//! Ported from agy-local-web (v5.5.7..v5.6.3, commits 26dfb39 / d4768e0 /
//! 25d2dc5 / ef70d51 / 873c0d2 / 45db153 / 919760b / 1413ff0). The win repo
//! previously persisted MCP server rows (Settings UI) but never executed them
//! in an agent turn — this module is the runtime half: per-turn tool
//! discovery with a TTL cache, lazy schema deferral, and tool-call dispatch.

mod client;

pub use client::{
    call_mcp_tool, discover_enabled_mcp_tools, invalidate_mcp_discovery_cache, McpToolSpec,
};