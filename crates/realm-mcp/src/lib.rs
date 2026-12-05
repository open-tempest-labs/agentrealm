//! MCP adapter, in both directions.
//!
//! * **Server** (streamable HTTP at `/mcp`, plus stdio): exposes the realm to
//!   MCP clients, including the agentdruids engine's existing MCP client path.
//!   Tools follow the agentdruids external-agent contract: `execute_task`,
//!   `receive_message`, `check_status`, plus `list_elementals`.
//! * **Client**: connects realm-bound MCP servers (`realms.mcp_servers`) and
//!   hands their tools to Elemental instances, filtered by `mcp_tools` patterns.
//!
//! Implementation plan: phases 3 (client) and 4 (server).

pub use rmcp;
