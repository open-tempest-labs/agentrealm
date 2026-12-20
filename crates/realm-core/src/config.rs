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
    /// Node state: provisioning lock files and the secrets env file. Default:
    /// `$XDG_DATA_HOME/agentrealm` (or `~/.local/share/agentrealm`).
    pub state_dir: Option<PathBuf>,
    /// agentdruids `config/mcp-servers.json`, read when generating realm
    /// manifests (interim until definitions move to the DB/API, #137/#138).
    pub mcp_servers_file: Option<PathBuf>,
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
            state_dir: None,
            mcp_servers_file: None,
        }
    }
}

/// Reject keys the config doesn't know, naming them. A common TOML mistake is a
/// top-level key written after a `[table]` header, which silently becomes
/// part of that table. Environment variables are not checked: deployments
/// pass unrelated `AGENTREALM_*` variables (e.g. the published port).
fn check_known_keys(path: &Path) -> Result<(), Box<figment::Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Box::new(figment::Error::from(format!("{}: {e}", path.display()))))?;
    let file: toml::Value = toml::from_str(&text)
        .map_err(|e| Box::new(figment::Error::from(format!("{}: {e}", path.display()))))?;
    let known = serde_json::to_value(RealmConfig::default()).unwrap_or_default();
    let mut unknown = Vec::new();
    collect_unknown(&file, &known, "", &mut unknown);
    if unknown.is_empty() {
        return Ok(());
    }
    Err(Box::new(figment::Error::from(format!(
        "unknown config key(s) in {}: {}. Top-level keys must come before the first [table] header.",
        path.display(),
        unknown.join(", ")
    ))))
}

fn collect_unknown(
    file: &toml::Value,
    known: &serde_json::Value,
    prefix: &str,
    out: &mut Vec<String>,
) {
    let (Some(table), Some(fields)) = (file.as_table(), known.as_object()) else {
        return;
    };
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match fields.get(key) {
            None => out.push(path),
            Some(sub) if sub.is_object() => collect_unknown(value, sub, &path, out),
            Some(_) => {}
        }
    }
}

impl RealmConfig {
    /// The node state directory (configured, or the XDG default).
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.clone().unwrap_or_else(|| {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
                })
                .unwrap_or_else(|| PathBuf::from("."))
                .join("agentrealm")
        })
    }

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
            check_known_keys(p)?;
            fig = fig.merge(Toml::file(p));
        }
        let mut cfg: Self = fig
            .merge(Env::prefixed("AGENTREALM_").split("__"))
            .extract()
            .map_err(Box::new)?;
        if let Some(p) = path {
            cfg.resolve_paths_against(p.parent().unwrap_or(Path::new(".")));
        }
        Ok(cfg)
    }

    /// Relative paths written in the config file are relative to that file,
    /// so `agentrealm` works from any directory. Paths set through
    /// `AGENTREALM_*` env vars keep the usual meaning (relative to the
    /// current directory).
    fn resolve_paths_against(&mut self, base: &Path) {
        let base = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
        let from_env = |var: &str| std::env::var_os(var).is_some();
        let resolve = |field: &mut Option<PathBuf>, var: &str| {
            if let Some(p) = field.as_mut()
                && p.is_relative()
                && !from_env(var)
            {
                *p = base.join(&*p);
            }
        };
        resolve(&mut self.prompts_dir, "AGENTREALM_PROMPTS_DIR");
        resolve(&mut self.mcp_servers_file, "AGENTREALM_MCP_SERVERS_FILE");
        resolve(&mut self.state_dir, "AGENTREALM_STATE_DIR");
        resolve(
            &mut self.auth.credentials_path,
            "AGENTREALM_AUTH__CREDENTIALS_PATH",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "agentrealm-config-{}-{}.toml",
            std::process::id(),
            contents.len()
        ));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn misplaced_top_level_keys_are_rejected_by_name() {
        let path = write(
            "realms = [\"a\"]\n[providers]\nollama_url = \"http://x\"\nmcp_servers_file = \"f\"\n",
        );
        let err = RealmConfig::load(Some(&path)).unwrap_err().to_string();
        assert!(err.contains("providers.mcp_servers_file"), "{err}");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn relative_paths_in_the_file_resolve_against_the_file() {
        if std::env::var_os("AGENTREALM_PROMPTS_DIR").is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("agentrealm-cfgdir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("node.toml");
        std::fs::write(&path, "prompts_dir = \"../prompts\"\n").unwrap();
        let cfg = RealmConfig::load(Some(&path)).unwrap();
        let expected = std::fs::canonicalize(&dir).unwrap().join("../prompts");
        assert_eq!(cfg.prompts_dir.as_deref(), Some(expected.as_path()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_example_config_is_valid() {
        let example =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/agentrealm.example.toml");
        let cfg = RealmConfig::load(Some(&example)).expect("example config loads");
        assert!(cfg.mcp_servers_file.is_some() && cfg.prompts_dir.is_some());
    }
}
