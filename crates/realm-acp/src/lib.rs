//! ACP adapter: the local interface to the realm.
//!
//! * [`agent`]: `agentrealm acp` serves the realm as an ACP agent over stdio,
//!   for editors (Zed, JetBrains) and other ACP clients.
//! * [`chat`]: `agentrealm chat` is a built-in terminal ACP client. It spawns
//!   `agentrealm acp` as a child process and talks to it over the protocol, so
//!   the terminal path exercises exactly what external clients use.
//!
//! Pinned to the ACP 2.x crate line used by oi-kit (protocol v1).

pub mod agent;
pub mod chat;

pub use agent::{AcpRealm, serve_stdio};
pub use agent_client_protocol as acp;
