//! Shared domain model, configuration and errors for agentrealm.

pub mod access;
pub mod config;
pub mod model;
pub mod session;

pub use config::RealmConfig;

#[derive(Debug, thiserror::Error)]
pub enum RealmError {
    #[error("realm `{0}` is not hosted by this node")]
    RealmNotHosted(String),
    #[error("elemental `{0}` not found or not bound to a hosted realm")]
    ElementalNotFound(String),
    #[error("elemental `{0}` has no resolvable model binding")]
    NoModelBinding(String),
    #[error("session `{0}` not found")]
    SessionNotFound(String),
    #[error("session capacity reached ({0})")]
    CapacityExceeded(usize),
    #[error("model provider error: {0}")]
    Provider(String),
    #[error("agent loop error: {0}")]
    Agent(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("authentication required: {0}")]
    AuthRequired(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}
