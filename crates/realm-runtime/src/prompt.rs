//! System prompt composition for an Elemental instance.
//!
//! Mirrors the agentdruids layer order: global → agent type (`elemental`) →
//! realm `promptLayer` → `promptConfig.agentExtension`. This is ordered
//! concatenation only; agentdruids' section/extension-point merging and
//! immutable-section checks (`PromptComposer`) are not reproduced. Exact parity
//! comes from the realm bundle API (agentdruids#138).

use std::path::{Path, PathBuf};

use crate::catalog::ResolvedElemental;

/// The placeholder agentdruids writes when no prompt was authored.
const DEFAULT_SYSTEM_PROMPT: &str = "Default system prompt";

#[derive(Debug, Clone, Default)]
pub struct PromptComposer {
    prompts_dir: Option<PathBuf>,
}

impl PromptComposer {
    pub fn new(prompts_dir: Option<PathBuf>) -> Self {
        Self { prompts_dir }
    }

    fn file_layer(&self, rel: &str) -> Option<String> {
        let path: PathBuf = self.prompts_dir.as_deref().map(|d| d.join(rel))?;
        read_nonempty(&path)
    }

    pub fn compose(&self, elemental: &ResolvedElemental) -> String {
        let def = &elemental.definition;
        let prompt_cfg = def.prompt_config.clone().unwrap_or_default();
        let mut layers: Vec<String> = Vec::new();

        if let Some(prefix) = &elemental.model.system_prompt_prefix {
            layers.push(prefix.clone());
        }
        layers.extend(self.file_layer("base/global.md"));
        layers.extend(self.file_layer("agent-types/elemental.md"));

        let minimal = prompt_cfg.base_template.as_deref() == Some("minimal");
        if !minimal && !prompt_cfg.disable_realm_prompt {
            let realm = &elemental.realm;
            let realm_layer = realm
                .prompt_layer
                .clone()
                .or_else(|| self.file_layer(&format!("realms/{}.md", realm.slug)));
            layers.extend(realm_layer);
        }

        match prompt_cfg.agent_extension {
            Some(ext) if !ext.trim().is_empty() => layers.push(ext),
            // Legacy path: agents without prompt_config carry llmConfig.systemPrompt.
            _ => layers.extend(
                def.llm_config
                    .system_prompt
                    .clone()
                    .filter(|p| !p.trim().is_empty() && p != DEFAULT_SYSTEM_PROMPT),
            ),
        }

        layers.push(identity(elemental));
        layers.join("\n\n")
    }
}

fn read_nonempty(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

fn identity(elemental: &ResolvedElemental) -> String {
    let def = &elemental.definition;
    let mut s = format!(
        "## Identity\nYou are the Elemental `{}` ({}), bound to the realm `{}` ({}).",
        def.slug, def.name, elemental.realm.slug, elemental.realm.name
    );
    if let Some(desc) = def.description.as_deref().filter(|d| !d.is_empty()) {
        s.push_str("\n\n");
        s.push_str(desc);
    }
    s
}

/// One Elemental's latest output in a session, shared with the others.
#[derive(Debug, Clone)]
pub struct Contribution {
    pub elemental: String,
    pub text: String,
}

/// Per-contribution cap so shared context can't crowd out the conversation.
const MAX_CONTRIBUTION_CHARS: usize = 4000;

fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}\n…[truncated]", &text[..i]),
        None => text.to_owned(),
    }
}

/// The context an embodied druid gives every Elemental turn (DESIGN §7.2):
/// who is directing, under what guidelines, the session brief, and what the
/// other Elementals have contributed. It sits alongside the Elemental's own
/// prompt layers; it never replaces them.
pub fn directing_context(
    principal: &realm_core::access::Principal,
    brief: Option<&str>,
    others: &[Contribution],
) -> Vec<(String, String)> {
    let druid = &principal.druid;
    let mut directing = format!(
        "## Directing druid\nYou are being directed by {}, acting as the druid `{}` ({}).",
        principal.user.label(),
        druid.slug,
        druid.name
    );
    if let Some(desc) = druid
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
    {
        directing.push_str("\n\n");
        directing.push_str(desc.trim());
    }
    let specialization = &druid.specialization;
    if specialization.as_object().is_some_and(|o| !o.is_empty()) {
        directing.push_str("\n\nSpecialization: ");
        directing.push_str(&specialization.to_string());
    }
    let guidelines = druid
        .prompt_config
        .as_ref()
        .and_then(|p| p.agent_extension.clone())
        .or_else(|| druid.system_prompt.clone())
        .filter(|g| !g.trim().is_empty() && g != DEFAULT_SYSTEM_PROMPT);
    if let Some(g) = guidelines {
        directing.push_str("\n\n### The druid's guidelines\n");
        directing.push_str(g.trim());
    }
    let mut parts = vec![("directing_druid".to_owned(), directing)];

    if let Some(brief) = brief.filter(|b| !b.trim().is_empty()) {
        parts.push((
            "session_brief".to_owned(),
            format!("## Session brief\n{}", brief.trim()),
        ));
    }
    if !others.is_empty() {
        let mut shared = String::from(
            "## Contributions from other Elementals in this session\nBuild on these where relevant.",
        );
        for c in others {
            shared.push_str(&format!(
                "\n\n### {}\n{}",
                c.elemental,
                truncate(c.text.trim(), MAX_CONTRIBUTION_CHARS)
            ));
        }
        parts.push(("session_contributions".to_owned(), shared));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use realm_core::{
        access::{ActingMode, Principal},
        model::{DruidDefinition, PromptConfig, UserRecord},
    };

    fn principal(extension: Option<&str>, system_prompt: Option<&str>) -> Principal {
        Principal {
            user: UserRecord {
                id: uuid::Uuid::nil(),
                email: Some("user@druids.dev".into()),
                display_name: None,
                roles: vec![],
            },
            druid: DruidDefinition {
                id: uuid::Uuid::nil(),
                slug: "campaign-coordinator-druid".into(),
                name: "Campaign Coordinator".into(),
                description: Some("Runs launch campaigns.".into()),
                status: "active".into(),
                specialization: serde_json::json!({}),
                accessible_realms: vec!["launch-visibility".into()],
                prompt_config: extension.map(|e| PromptConfig {
                    agent_extension: Some(e.into()),
                    ..Default::default()
                }),
                system_prompt: system_prompt.map(Into::into),
                resource_access: None,
            },
            realms: vec!["launch-visibility".into()],
            mode: ActingMode::Embodied,
        }
    }

    #[test]
    fn directing_context_carries_druid_brief_and_others() {
        let parts = directing_context(
            &principal(Some("Keep it factual."), Some("ignored")),
            Some("Launch agentrealm to platform engineers."),
            &[Contribution {
                elemental: "positioner-elemental".into(),
                text: "Realm-based orchestration.".into(),
            }],
        );
        let names: Vec<_> = parts.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            ["directing_druid", "session_brief", "session_contributions"]
        );
        assert!(
            parts[0]
                .1
                .contains("user@druids.dev, acting as the druid `campaign-coordinator-druid`")
        );
        assert!(parts[0].1.contains("Keep it factual.") && !parts[0].1.contains("ignored"));
        assert!(parts[2].1.contains("### positioner-elemental"));
    }

    #[test]
    fn placeholder_prompts_and_empty_sections_are_omitted() {
        let parts = directing_context(
            &principal(None, Some(DEFAULT_SYSTEM_PROMPT)),
            Some("  "),
            &[],
        );
        assert_eq!(parts.len(), 1);
        assert!(!parts[0].1.contains("guidelines"));
    }

    #[test]
    fn contributions_are_truncated_on_char_boundaries() {
        let long = "é".repeat(MAX_CONTRIBUTION_CHARS + 10);
        assert!(truncate(&long, MAX_CONTRIBUTION_CHARS).ends_with("[truncated]"));
        assert_eq!(truncate("short", 10), "short");
    }
}
