//! A2UI adapter: turns realm session events into declarative A2UI surfaces so
//! AI-driven UIs can render Elemental progress, results and input requests.
//! A2UI messages travel inside A2A artifacts and ACP updates; nothing else in
//! the realm depends on A2UI types.
//!
//! Implementation plan: phase 6.

pub use a2ui_types as a2ui;
