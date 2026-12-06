//! Realm runtime: the catalog of hosted realms/Elementals and per-session
//! Elemental instances.
//!
//! Every [`RealmSession`] gets *fresh* [`ElementalInstance`]s built from the
//! catalog's definitions, so concurrent sessions never share conversation
//! state, tool connections or cancellation.
//!
//! Provisioned secrets reach providers through [`RuntimeSettings::secret`].
//!
//! The agentic loop itself is provided by the Goose Development Kit
//! (`oi-kit-agent`); see `docs/DESIGN.md` §5 and the implementation plan.

pub mod access;
pub mod agent;
pub mod catalog;
pub mod instance;
pub mod prompt;
pub mod provider;
pub mod sessions;
pub mod tools;

pub use access::{EligibleDruid, UserAccess, resolve_access};
pub use catalog::RealmCatalog;
pub use instance::{ElementalInstance, TurnOutput};
pub use sessions::{RealmSession, SessionRegistry};

/// Re-exported so adapters and the binary share one GDK version.
pub use oi_kit_agent as gdk_agent;
pub use oi_kit_providers as gdk_providers;

/// Node-wide settings every Elemental instance is built with.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    pub providers: realm_core::config::ProvidersConfig,
    pub prompts: prompt::PromptComposer,
    /// Used when an Elemental's `llmConfig.agenticLoop.maxIterations` is unset.
    pub default_max_turns: u32,
    /// Secrets provisioned by `agentrealm install` (the node's secrets file).
    /// The process environment takes precedence over these.
    pub secrets: std::collections::HashMap<String, String>,
    /// Where `file:///` paths live on this node (provisioned mounts).
    pub files: std::sync::Arc<tools::FileAccess>,
}

impl RuntimeSettings {
    /// A secret by name: process environment first, then provisioned secrets.
    pub fn secret(&self, name: &str) -> Option<String> {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| self.secrets.get(name).cloned().filter(|v| !v.is_empty()))
    }
}

impl RuntimeSettings {
    pub fn from_config(cfg: &realm_core::RealmConfig) -> Self {
        Self {
            providers: cfg.providers.clone(),
            prompts: prompt::PromptComposer::new(cfg.prompts_dir.clone()),
            default_max_turns: cfg.limits.max_turns,
            secrets: Default::default(),
            files: std::sync::Arc::new(tools::FileAccess {
                mounts: Default::default(),
                in_container: tools::FileAccess::detect_container(),
            }),
        }
    }
}
