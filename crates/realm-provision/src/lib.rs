//! Realm provisioning for agentrealm nodes (DESIGN §8.5).
//!
//! `install`, `upgrade` and `status` share one reconcile engine:
//! [`generate`] a requirements manifest (interim: from `druids_core`; later
//! served by agentdruids), [`plan`] it against the node's [`state`] lock file
//! and observations, gather operator inputs, apply, and verify.

pub mod generate;
pub mod manifest;
pub mod plan;
pub mod reconcile;
pub mod state;

pub use manifest::RealmManifest;
pub use plan::{Class, Plan};
pub use reconcile::{Answers, Check, Provisioner};
pub use state::{Lock, NodeState};

#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    #[error("source of truth: {0}")]
    Source(String),
    #[error("blocked:\n  - {}", .0.join("\n  - "))]
    Blocked(Vec<String>),
    #[error("missing input (interactive or --answers):\n  - {}", .0.join("\n  - "))]
    MissingInput(Vec<String>),
    #[error(
        "the plan changed since it was shown (another reconciliation ran?); review it and retry"
    )]
    PlanChanged,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("Ollama: {0}")]
    Ollama(String),
    #[error("answers file: {0}")]
    Answers(String),
    /// An input (typed or from an answers file) can't be used.
    #[error("{0}")]
    Input(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, ProvisionError>;
