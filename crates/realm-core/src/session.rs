//! Session identity and the context the engine sends with each activity.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use uuid::Uuid;

/// A realm-local session. Each one owns fresh Elemental instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RealmSessionId(pub Uuid);

impl RealmSessionId {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for RealmSessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RealmSessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Where a session came from. Determines auth and how results are returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOrigin {
    /// The agentdruids engine dispatching an activity (A2A or MCP).
    Engine { coordination_session_id: String },
    /// A local client (ACP, e.g. an editor or the goose CLI).
    Local,
}

/// The activity payload, shaped after agentdruids' `execute_task` contract
/// (`taskDescription`, `parameters`, `context{sessionId, stepId, previousOutputs}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityRequest {
    /// Target Elemental slug within one of this node's realms.
    pub elemental: String,
    pub task_description: String,
    #[serde(default)]
    pub parameters: Value,
    #[serde(default)]
    pub context: ActivityContext,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityContext {
    pub session_id: Option<String>,
    pub step_id: Option<String>,
    #[serde(default)]
    pub previous_outputs: Value,
}
