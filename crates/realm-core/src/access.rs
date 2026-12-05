//! Who is acting in a realm session, and what they may reach (DESIGN §7).

use serde::{Deserialize, Serialize};

use crate::model::{DruidDefinition, Slug, UserRecord};

/// A user identity established by the OIDC issuer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserIdentity {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActingMode {
    /// The user acts *as* the druid, addressing Elementals directly
    /// (`sub=druid, act={user}`).
    Embodied,
    /// The druid acts for the user, e.g. dispatched by the engine
    /// (`sub=user, act={druid}`).
    Orchestrated,
}

/// The principal a realm session runs under.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Principal {
    pub user: UserRecord,
    pub druid: DruidDefinition,
    /// `druid.accessible_realms` ∩ realms hosted on this node.
    pub realms: Vec<Slug>,
    pub mode: ActingMode,
}

impl Principal {
    pub fn may_reach(&self, realm: &str) -> bool {
        self.realms.iter().any(|r| r == realm)
    }

    /// "user@x as druid-y", for banners and audit lines.
    pub fn label(&self) -> String {
        format!("{} as {}", self.user.label(), self.druid.slug)
    }
}
