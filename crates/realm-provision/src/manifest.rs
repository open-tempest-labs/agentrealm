//! The requirements manifest: what a node must provide for a realm to work
//! (DESIGN §8.5). The shape follows agentdruids' domain-bundle
//! `requirements.json`, extended with node fields, so the two can become one
//! shared format (agentdruids#143).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Version of this manifest schema.
pub const MANIFEST_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealmManifest {
    pub schema_version: u32,
    pub realm: String,
    /// Where the manifest came from (e.g. `druids_core (interim)` or an API URL).
    pub source: String,
    /// Version of the shared permission rules the deployment implements.
    pub permission_rules_version: u32,
    /// Oldest agentrealm that can satisfy this manifest, if the deployment says.
    pub min_agentrealm_version: Option<String>,
    pub policy: PolicySettings,
    pub mcp_servers: Vec<ServerRequirement>,
    pub models: Vec<ModelRequirement>,
    /// Secrets the node must hold: server credentials and cloud API keys.
    pub secrets: Vec<SecretRequirement>,
    /// Container paths referenced by `file:///` grants (DESIGN §8.4).
    pub paths: Vec<PathRequirement>,
    /// Requirements that could not be determined. Each one **blocks**
    /// provisioning: treating unknown requirements as absent would let an
    /// upgrade remove credentials or report a realm healthy when it isn't.
    #[serde(default)]
    pub problems: Vec<String>,
    /// Things worth an operator's attention that don't block provisioning.
    pub warnings: Vec<String>,
}

impl RealmManifest {
    /// Stable content hash, recorded in the lock file and compared to detect
    /// drift. Warnings and the source don't change what must be provisioned,
    /// so they're excluded.
    pub fn content_hash(&self) -> String {
        let mut basis = self.clone();
        basis.warnings.clear();
        basis.source.clear();
        let bytes = serde_json::to_vec(&basis).unwrap_or_default();
        let digest = Sha256::digest(bytes);
        format!("sha256:{}", hex(&digest))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Deployment-wide policy modes both runtimes must share.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySettings {
    /// `warn` or `reject` for legacy bare `mcpTools` names.
    pub legacy_bare_names: String,
}

impl Default for PolicySettings {
    fn default() -> Self {
        Self {
            legacy_bare_names: "warn".into(),
        }
    }
}

/// Where an MCP server can run (DESIGN §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Locality {
    /// Same endpoint from any machine; the node connects directly.
    Anywhere,
    /// Runs with the agentdruids deployment; reached via the druids gateway.
    Central,
    /// Must run on the node, next to its data.
    Node,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerRequirement {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub base_url: Option<String>,
    pub locality: Locality,
    /// True when locality was inferred because the definition doesn't
    /// declare one yet (#137).
    pub locality_inferred: bool,
    /// Elementals granted tools on this server.
    pub used_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRequirement {
    pub provider: String,
    pub model: String,
    pub used_by: Vec<String>,
}

impl ModelRequirement {
    /// Served by the node's native Ollama (agentdruids `ollama` or `local`).
    pub fn is_ollama(&self) -> bool {
        matches!(self.provider.as_str(), "ollama" | "local")
    }

    pub fn key(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequirement {
    /// Environment-style name, e.g. `GITHUB_TOKEN`. Never a value.
    pub name: String,
    pub description: String,
    pub used_by: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathRequirement {
    /// A container path such as `/app/data/reports`.
    pub container_path: String,
    pub used_by: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> RealmManifest {
        RealmManifest {
            schema_version: MANIFEST_SCHEMA,
            realm: "r".into(),
            source: "a".into(),
            permission_rules_version: 1,
            min_agentrealm_version: None,
            policy: PolicySettings::default(),
            mcp_servers: vec![],
            models: vec![ModelRequirement {
                provider: "ollama".into(),
                model: "gemma4:31b".into(),
                used_by: vec!["e".into()],
            }],
            secrets: vec![],
            paths: vec![],
            problems: vec![],
            warnings: vec![],
        }
    }

    #[test]
    fn hash_ignores_warnings_and_source_but_not_requirements() {
        let a = manifest();
        let mut b = a.clone();
        b.source = "b".into();
        b.warnings.push("note".into());
        assert_eq!(a.content_hash(), b.content_hash());
        b.models[0].model = "gemma4:12b".into();
        assert_ne!(a.content_hash(), b.content_hash());
        assert!(a.content_hash().starts_with("sha256:"));
    }
}
