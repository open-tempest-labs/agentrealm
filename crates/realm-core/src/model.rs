//! Domain model mirrored from the agentdruids `druids_core` schema.
//!
//! agentdruids is the source of truth; these types are read-only projections of
//! `druids_core.realms`, `druids_core.agents` (type = 'elemental') and
//! `druids_core.model_configurations`. JSONB columns use camelCase keys because
//! they are written by the TypeScript engine.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Runtime identity of a realm or agent: the `slug_id` column.
pub type Slug = String;

/// A realm hosted (in whole or in part) by this agentrealm node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Realm {
    pub id: Uuid,
    pub slug: Slug,
    pub name: String,
    pub description: Option<String>,
    pub realm_type: String,
    pub status: String,
    /// Raw `configuration` JSONB (tool policies, networking, resource limits, ...).
    pub configuration: Value,
    /// `configuration.promptLayer`, the realm layer of the composed system prompt.
    pub prompt_layer: Option<String>,
    /// MCP server ids bound to the realm (`realms.mcp_servers`).
    pub mcp_servers: Vec<String>,
}

/// An Elemental definition: a domain specialist bound to exactly one realm.
///
/// This is a *definition*. Every realm session instantiates its own
/// [`ElementalInstance`](../../realm_runtime/index.html) from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementalDefinition {
    pub id: Uuid,
    pub slug: Slug,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub capabilities: Value,
    pub specialization: Value,
    pub personality: Value,
    /// Tool patterns such as `"github:*"` or `"server:tool_*"`.
    pub mcp_tools: Vec<String>,
    pub tool_permissions: Value,
    pub llm_config: LlmConfig,
    pub realm_access: RealmAccess,
    pub prompt_config: Option<PromptConfig>,
    pub resource_access: Option<ResourceAccess>,
    pub version: i32,
}

impl ElementalDefinition {
    pub fn bound_realm(&self) -> Option<&str> {
        self.realm_access.bound_realm_id.as_deref()
    }
}

/// `agents.llm_config` JSONB.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub top_p: Option<f64>,
    pub system_prompt: Option<String>,
    pub context_window: Option<u32>,
    /// Reference to a named row in `model_configurations`; takes precedence when set.
    pub model_config_id: Option<String>,
    pub agentic_loop: Option<AgenticLoop>,
    #[serde(default)]
    pub additional_parameters: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgenticLoop {
    #[serde(default)]
    pub enabled: bool,
    pub max_iterations: Option<u32>,
    pub stop_on_no_tools: Option<bool>,
}

/// `agents.realm_access` JSONB. Elementals use `boundRealmId`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RealmAccess {
    pub bound_realm_id: Option<Slug>,
    pub current_realm_id: Option<Slug>,
}

/// `agents.prompt_config` JSONB.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptConfig {
    pub base_template: Option<String>,
    pub agent_extension: Option<String>,
    #[serde(default)]
    pub disable_realm_prompt: bool,
}

/// `agents.resource_access` JSONB: gates file and URL tools.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceAccess {
    #[serde(default)]
    pub allowed_locations: Vec<String>,
    #[serde(default)]
    pub allowed_file_paths: Vec<String>,
    #[serde(default)]
    pub allowed_urls: Vec<String>,
}

impl ResourceAccess {
    /// All grant patterns: `allowedLocations` ∪ `allowedFilePaths` ∪
    /// `allowedUrls` (docs/permissions.md §2).
    pub fn grants(&self) -> Vec<String> {
        self.allowed_locations
            .iter()
            .chain(&self.allowed_file_paths)
            .chain(&self.allowed_urls)
            .cloned()
            .collect()
    }
}

/// A row of `druids_core.model_configurations`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfiguration {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model: String,
    pub temperature: f64,
    pub max_tokens: i32,
    pub top_p: Option<f64>,
    pub system_prompt_prefix: Option<String>,
    pub is_default: bool,
    pub is_active: bool,
}

/// The model an Elemental instance will actually be bound to, after resolving
/// `llmConfig.modelConfigId` against `model_configurations` and applying defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelBinding {
    pub provider: String,
    pub model: String,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub system_prompt_prefix: Option<String>,
}

impl ModelBinding {
    /// Resolve the effective binding. A named configuration wins over inline
    /// `llmConfig` fields, mirroring the agentdruids `modelConfigId` semantics.
    pub fn resolve(llm: &LlmConfig, named: Option<&ModelConfiguration>) -> Option<Self> {
        if let Some(m) = named {
            return Some(Self {
                provider: m.provider.clone(),
                model: m.model.clone(),
                temperature: Some(m.temperature),
                max_tokens: u32::try_from(m.max_tokens).ok(),
                system_prompt_prefix: m.system_prompt_prefix.clone(),
            });
        }
        Some(Self {
            provider: llm.provider.clone()?,
            model: llm.model.clone()?,
            temperature: llm.temperature,
            max_tokens: llm.max_tokens,
            system_prompt_prefix: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_config_parses_engine_json() {
        let cfg: LlmConfig = serde_json::from_value(serde_json::json!({
            "provider": "ollama",
            "model": "llama3.1",
            "maxTokens": 2048,
            "modelConfigId": "fast",
            "agenticLoop": { "enabled": true, "maxIterations": 8 }
        }))
        .unwrap();
        assert_eq!(cfg.max_tokens, Some(2048));
        assert_eq!(cfg.model_config_id.as_deref(), Some("fast"));
        assert_eq!(cfg.agentic_loop.unwrap().max_iterations, Some(8));
    }

    #[test]
    fn named_configuration_wins() {
        let llm = LlmConfig {
            provider: Some("ollama".into()),
            model: Some("llama3.1".into()),
            ..Default::default()
        };
        let named = ModelConfiguration {
            id: "smart".into(),
            name: "Smart".into(),
            provider: "anthropic".into(),
            model: "claude-opus-5-5".into(),
            temperature: 0.2,
            max_tokens: 8192,
            top_p: None,
            system_prompt_prefix: None,
            is_default: false,
            is_active: true,
        };
        let b = ModelBinding::resolve(&llm, Some(&named)).unwrap();
        assert_eq!(b.provider, "anthropic");
        assert_eq!(ModelBinding::resolve(&llm, None).unwrap().model, "llama3.1");
    }
}

/// A Druid definition (`druids_core.agents`, type = 'druid'). In agentrealm a
/// druid is a *role* a user assumes (DESIGN §7): its realms bound what the
/// session may reach, and its guidelines direct the Elementals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DruidDefinition {
    pub id: Uuid,
    pub slug: Slug,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub specialization: Value,
    /// Realm slugs from `realm_access.accessibleRealms`.
    pub accessible_realms: Vec<Slug>,
    pub prompt_config: Option<PromptConfig>,
    pub system_prompt: Option<String>,
    /// The druid's own file/URL grants. In embodied mode the effective
    /// permission is Elemental ∩ druid, and empty grants nothing
    /// (docs/permissions.md §5).
    pub resource_access: Option<ResourceAccess>,
}

/// Parse `realm_access.accessibleRealms`, which agentdruids stores either as
/// plain slugs or as `{realmId, permissions, ...}` grant objects.
pub fn accessible_realms(realm_access: &Value) -> Vec<Slug> {
    realm_access
        .get("accessibleRealms")
        .and_then(Value::as_array)
        .map(|grants| {
            grants
                .iter()
                .filter_map(|g| match g {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o.get("realmId").and_then(Value::as_str).map(str::to_owned),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// An agentdruids user (`druids_core.users`) with roles.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub id: Uuid,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub roles: Vec<String>,
}

impl UserRecord {
    pub fn is_admin(&self) -> bool {
        self.roles.iter().any(|r| r == "admin")
    }

    pub fn label(&self) -> String {
        self.email
            .clone()
            .or_else(|| self.display_name.clone())
            .unwrap_or_else(|| self.id.to_string())
    }
}

#[cfg(test)]
mod druid_tests {
    use super::*;

    #[test]
    fn accessible_realms_accepts_both_shapes() {
        let plain = serde_json::json!({"accessibleRealms": ["ets", "launch-visibility"]});
        assert_eq!(accessible_realms(&plain), ["ets", "launch-visibility"]);
        let grants = serde_json::json!({"accessibleRealms": [
            {"realmId": "ets", "permissions": ["read"]}, {"bogus": true}
        ]});
        assert_eq!(accessible_realms(&grants), ["ets"]);
        assert!(accessible_realms(&serde_json::json!({})).is_empty());
    }
}
