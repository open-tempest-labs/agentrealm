//! A2A adapter: the remote extension interface used by the agentdruids engine.
//!
//! Each hosted Elemental is advertised as an A2A skill on the node's agent card
//! (`/.well-known/agent-card.json`). An engine activity maps to an A2A task;
//! task status/artifact streaming (SSE) provides the push channel the engine
//! lacks today.
//!
//! Implementation plan: phase 4.

pub use a2a;
pub use a2a_server;
