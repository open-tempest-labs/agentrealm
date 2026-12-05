//! Node configuration: `config/agentrealm.toml` overlaid by `AGENTREALM_*` env vars.
//!
//! Nested keys use a double underscore, e.g. `AGENTREALM_DATABASE__URL`.

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::model::Slug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealmConfig {
    /// Stable identifier of this node, advertised in the A2A agent card.
    pub node_id: String,
    /// Realm slugs this node hosts. Elementals bound to these realms are loadable.
    pub realms: Vec<Slug>,
    pub http: HttpConfig,
    pub database: DatabaseConfig,
    pub engine: EngineConfig,
    pub limits: LimitsConfig,
    pub providers: ProvidersConfig,
    pub auth: AuthConfig,
    /// agentdruids `prompts/` directory (global and agent-type prompt layers).
    /// Interim until the realm bundle API serves prompt layers (agentdruids#138).
    pub prompts_dir: Option<PathBuf>,
}

/// Model provider endpoints. API keys are read from the conventional env vars
/// (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OLLAMA_API_KEY`), never from config files.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvidersConfig {
    pub ollama_url: String,
    pub openai_url: String,
    pub anthropic_url: String,
}

/// OIDC settings for user login (device authorization grant, DESIGN §7.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    /// Issuer as users' browsers and tokens see it (`iss`).
    pub issuer: String,
    /// Optional back-channel base used by this process to reach the issuer
    /// (e.g. `http://host.docker.internal:5556/dex` inside a container).
    pub internal_issuer: Option<String>,
    pub client_id: String,
    pub scopes: String,
    /// Where login credentials are cached. Default:
    /// `$XDG_CONFIG_HOME/agentrealm/credentials.json` (or `~/.config/...`).
    pub credentials_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpConfig {
    pub bind: String,
    /// Externally reachable base URL (used in the A2A agent card).
    pub public_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// agentdruids Postgres. This node only reads `druids_core`.
    pub url: String,
    pub max_connections: u32,
    /// How often realm metadata is reloaded from the database.
    pub refresh_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineConfig {
    /// Base URL of the agentdruids app (`druids-app`).
    pub url: String,
    /// Bearer token accepted from / presented to the engine. Interim mechanism
    /// matching agentdruids `INTERNAL_SERVICE_TOKEN`; RFC 8693 exchange is the target.
    pub service_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LimitsConfig {
    pub max_concurrent_sessions: usize,
    pub session_idle_timeout_secs: u64,
    pub max_turns: u32,
}

impl Default for RealmConfig {
    fn default() -> Self {
        Self {
            node_id: "agentrealm-local".into(),
            realms: Vec::new(),
            http: HttpConfig {
                bind: "0.0.0.0:7700".into(),
                public_url: "http://localhost:7700".into(),
            },
            database: DatabaseConfig {
                url: "postgresql://druids_user:druids_pass_dev@localhost:5432/druids".into(),
                max_connections: 8,
                refresh_secs: 60,
            },
            engine: EngineConfig {
                url: "http://druids-app:3000".into(),
                service_token: None,
            },
            limits: LimitsConfig {
                max_concurrent_sessions: 64,
                session_idle_timeout_secs: 1800,
                max_turns: 10,
            },
            providers: ProvidersConfig {
                ollama_url: "http://localhost:11434".into(),
                openai_url: "https://api.openai.com".into(),
                anthropic_url: "https://api.anthropic.com".into(),
            },
            auth: AuthConfig {
                issuer: "http://localhost:5556/dex".into(),
                internal_issuer: None,
                client_id: "agentrealm".into(),
                scopes: "openid email profile groups offline_access".into(),
                credentials_path: None,
            },
            prompts_dir: None,
        }
    }
}

impl RealmConfig {
    pub fn load(path: Option<&Path>) -> Result<Self, Box<figment::Error>> {
        let mut fig = Figment::from(Serialized::defaults(Self::default()));
        if let Some(p) = path {
            // Figment treats a missing file as empty; a mistyped `-c` must not
            // silently start a node that hosts nothing.
            if !p.is_file() {
                return Err(Box::new(figment::Error::from(format!(
                    "config file not found: {}",
                    p.display()
                ))));
            }
            fig = fig.merge(Toml::file(p));
        }
        fig.merge(Env::prefixed("AGENTREALM_").split("__"))
            .extract()
            .map_err(Box::new)
    }
}
