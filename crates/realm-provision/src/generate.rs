//! Interim manifest generation on the node, by interrogating `druids_core` and
//! agentdruids' `config/mcp-servers.json`, the same way domain-bundle export
//! does. Replaced by the manifest served with the realm bundle (#138).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use realm_core::model::{ElementalDefinition, ModelBinding};
use realm_store::RealmStore;
use serde::Deserialize;

use crate::{
    ProvisionError, Result,
    manifest::{
        Locality, MANIFEST_SCHEMA, ModelRequirement, PathRequirement, PolicySettings,
        RealmManifest, SecretRequirement, ServerRequirement,
    },
};

/// agentdruids built-in tools: `mcpTools` may name these without a server.
const BUILTIN_TOOLS: &[&str] = &[
    "message_agent",
    "delegate_task",
    "assign_simple_task",
    "get_step_content",
    "travel_to_realm",
    "get_current_realm",
    "get_realm_elementals",
    "read_file",
    "write_file",
    "list_files",
    "process_files_batch",
    "fetch_url",
    "search_worldtree",
];

/// agentdruids `config/mcp-servers.json`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServersFile {
    #[serde(default)]
    pub servers: HashMap<String, ServerDef>,
    #[serde(default)]
    pub realm_bindings: HashMap<String, RealmBinding>,
}

#[derive(Debug, Deserialize)]
pub struct RealmBinding {
    #[serde(default)]
    pub servers: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerDef {
    pub name: Option<String>,
    #[serde(default)]
    pub transport: String,
    pub base_url: Option<String>,
    pub command: Option<String>,
    pub authentication: Option<Authentication>,
    /// Not in agentdruids yet (#137); honoured when present.
    pub locality: Option<Locality>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Authentication {
    #[serde(rename = "type", default)]
    pub kind: String,
    pub env_var: Option<String>,
}

impl ServersFile {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ProvisionError::Source(format!("reading {}: {e}", path.display())))?;
        serde_json::from_str(&text)
            .map_err(|e| ProvisionError::Source(format!("parsing {}: {e}", path.display())))
    }
}

/// Infer locality for definitions that don't declare one yet: stdio commands
/// and host-relative URLs (loopback, single-label service names, private
/// addresses) only work next to the druids deployment, so they're `central`;
/// other URLs are reachable from `anywhere`.
pub fn infer_locality(def: &ServerDef) -> Locality {
    use std::net::IpAddr;
    let Some(url) = def.base_url.as_deref() else {
        return Locality::Central;
    };
    let Ok(parsed) = url::Url::parse(url) else {
        return Locality::Central;
    };
    let host_relative = match parsed.host() {
        None => true,
        Some(url::Host::Ipv4(ip)) => is_local_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_local_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(name)) => {
            let name = name.to_ascii_lowercase();
            name == "localhost"
                || name.ends_with(".localhost")
                || name.ends_with(".local")
                || name == "host.docker.internal"
                // Single-label names: Docker/Compose service names.
                || !name.contains('.')
        }
    };
    if host_relative {
        Locality::Central
    } else {
        Locality::Anywhere
    }
}

/// Loopback, private, link-local and unique-local addresses only work next
/// to the deployment that uses them.
fn is_local_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || (first & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (first & 0xffc0) == 0xfe80 // link local fe80::/10
                || v6.to_ipv4_mapped().is_some_and(|v4| is_local_ip(v4.into()))
        }
    }
}

/// The directory a `file:///` grant needs mounted: its literal prefix up to
/// the first wildcard, or the parent of an exact file grant.
pub fn grant_mount_path(grant: &str) -> Option<String> {
    let path = grant.strip_prefix("file://")?;
    let literal_end = path.find(['*', '?']).unwrap_or(path.len());
    // The directory is everything before the last '/' of the literal part:
    // a wildcard may sit mid-segment (`report-*.csv`), and an exact grant
    // names a file.
    let literal = &path[..literal_end];
    let dir = match literal.rfind('/') {
        Some(0) | None => "/".to_owned(),
        Some(i) => literal[..i].to_owned(),
    };
    Some(dir)
}

/// Drop paths already covered by a parent path in the set.
fn collapse_nested(paths: BTreeMap<String, BTreeSet<String>>) -> Vec<PathRequirement> {
    let mut out: Vec<PathRequirement> = Vec::new();
    for (path, users) in paths {
        if let Some(parent) = out.iter_mut().find(|p| {
            p.container_path == "/" || path.starts_with(&format!("{}/", p.container_path))
        }) {
            parent.used_by.extend(users);
            parent.used_by.sort();
            parent.used_by.dedup();
        } else {
            out.push(PathRequirement {
                container_path: path,
                used_by: users.into_iter().collect(),
            });
        }
    }
    out
}

/// Generate the manifest for `realm` from the source of truth.
pub async fn generate(
    store: &dyn RealmStore,
    realm_slug: &str,
    servers_file: Option<&ServersFile>,
) -> Result<RealmManifest> {
    let store_err = |e: realm_store::StoreError| ProvisionError::Source(e.to_string());
    let realm = store
        .realm(realm_slug)
        .await
        .map_err(store_err)?
        .ok_or_else(|| ProvisionError::Source(format!("realm `{realm_slug}` not found")))?;
    let elementals: Vec<ElementalDefinition> = store
        .elementals_for_realm(realm_slug)
        .await
        .map_err(store_err)?;
    let mut warnings = Vec::new();
    let mut problems = Vec::new();

    // MCP servers bound to the realm (DB first, config fallback, as agentdruids).
    let empty = ServersFile::default();
    let file = servers_file.unwrap_or(&empty);
    let mut bound = realm.mcp_servers.clone();
    if bound.is_empty()
        && let Some(binding) = file.realm_bindings.get(realm_slug)
    {
        bound = binding.servers.clone();
    }
    if !bound.is_empty() && servers_file.is_none() {
        problems.push(format!(
            "realm binds MCP servers ({}) but no mcp_servers_file is configured, so their \
             requirements are unknown",
            bound.join(", ")
        ));
    }

    let mut secrets: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    let mut servers = Vec::new();
    for id in &bound {
        let users: Vec<String> = elementals
            .iter()
            .filter(|e| {
                e.mcp_tools
                    .iter()
                    .any(|t| t.split_once(':').is_some_and(|(s, _)| s == id))
            })
            .map(|e| e.slug.clone())
            .collect();
        let Some(def) = file.servers.get(id) else {
            if servers_file.is_some() {
                problems.push(format!(
                    "MCP server `{id}` is bound to the realm but not defined in mcp_servers_file"
                ));
            }
            continue;
        };
        let (locality, inferred) = match def.locality {
            Some(l) => (l, false),
            None => (infer_locality(def), true),
        };
        // Central servers are reached through the druids gateway and keep
        // their credentials central (DESIGN §8.2); only servers the node
        // connects to itself need node-held secrets.
        if locality != Locality::Central
            && let Some(auth) = &def.authentication
            && auth.kind != "none"
            && let Some(var) = &auth.env_var
        {
            let entry = secrets
                .entry(var.clone())
                .or_insert_with(|| (format!("credential for MCP server `{id}`"), BTreeSet::new()));
            entry.1.extend(users.iter().cloned());
        }
        servers.push(ServerRequirement {
            id: id.clone(),
            name: def.name.clone().unwrap_or_else(|| id.clone()),
            transport: def.transport.clone(),
            base_url: def.base_url.clone(),
            locality,
            locality_inferred: inferred,
            used_by: users,
        });
    }

    // Models, resolved through named configurations like the runtime does.
    let mut models: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for e in &elementals {
        let named = match e.llm_config.model_config_id.as_deref() {
            Some(id) => store.model_configuration(id).await.map_err(store_err)?,
            None => None,
        };
        match ModelBinding::resolve(&e.llm_config, named.as_ref()) {
            Some(b) => {
                models
                    .entry((b.provider.clone(), b.model.clone()))
                    .or_default()
                    .insert(e.slug.clone());
                let key = match b.provider.as_str() {
                    "openai" => Some("OPENAI_API_KEY"),
                    "anthropic" => Some("ANTHROPIC_API_KEY"),
                    _ => None,
                };
                if let Some(key) = key {
                    secrets
                        .entry(key.to_owned())
                        .or_insert_with(|| (format!("API key for {}", b.provider), BTreeSet::new()))
                        .1
                        .insert(e.slug.clone());
                }
            }
            None => problems.push(format!(
                "Elemental `{}` has no resolvable model (llmConfig provider/model or modelConfigId)",
                e.slug
            )),
        }

        for entry in &e.mcp_tools {
            if !entry.contains(':') && !BUILTIN_TOOLS.contains(&entry.as_str()) {
                warnings.push(format!(
                    "Elemental `{}` grants legacy bare tool name `{entry}` (matches on every bound server)",
                    e.slug
                ));
            }
        }
    }

    // Container paths behind file:/// grants.
    let mut paths: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for e in &elementals {
        for grant in e
            .resource_access
            .as_ref()
            .map(|r| r.grants())
            .unwrap_or_default()
        {
            if let Some(dir) = grant_mount_path(&grant) {
                paths.entry(dir).or_default().insert(e.slug.clone());
            }
        }
    }

    Ok(RealmManifest {
        schema_version: MANIFEST_SCHEMA,
        realm: realm_slug.to_owned(),
        source: "druids_core (interim, generated on this node)".into(),
        // Generated locally, so the deployment's rules version is unknown;
        // assume the bundled one until the API declares it (#143).
        permission_rules_version: realm_policy::conformance::SUPPORTED_VERSIONS[0],
        min_agentrealm_version: None,
        policy: PolicySettings::default(),
        mcp_servers: servers,
        models: models
            .into_iter()
            .map(|((provider, model), users)| ModelRequirement {
                provider,
                model,
                used_by: users.into_iter().collect(),
            })
            .collect(),
        secrets: secrets
            .into_iter()
            .map(|(name, (description, users))| SecretRequirement {
                name,
                description,
                used_by: users.into_iter().collect(),
            })
            .collect(),
        paths: collapse_nested(paths),
        problems,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(url: Option<&str>) -> ServerDef {
        ServerDef {
            name: None,
            transport: "http".into(),
            base_url: url.map(Into::into),
            command: None,
            authentication: None,
            locality: None,
        }
    }

    #[test]
    fn locality_is_inferred_from_the_endpoint() {
        assert_eq!(
            infer_locality(&def(Some("https://api.githubcopilot.com/mcp/"))),
            Locality::Anywhere
        );
        for host_relative in [
            "http://localhost:3001/mcp",
            "http://127.0.0.1:9000",
            "http://druids-mcp:3003/mcp",
            "http://10.1.2.3/mcp",
            "http://192.168.1.5:80",
            "http://[::1]:8080",
            "http://[fd12:3456::1]/mcp",
            "http://[fe80::1]/mcp",
            "http://172.16.0.5/mcp",
            "http://api.localhost/mcp",
        ] {
            assert_eq!(
                infer_locality(&def(Some(host_relative))),
                Locality::Central,
                "{host_relative}"
            );
        }
        assert_eq!(
            infer_locality(&def(None)),
            Locality::Central,
            "stdio runs on the druids host"
        );
        for public in [
            "http://[2001:4860:4860::8888]/mcp",
            "http://8.8.8.8/mcp",
            "https://172.32.0.1/mcp",
        ] {
            assert_eq!(
                infer_locality(&def(Some(public))),
                Locality::Anywhere,
                "{public}"
            );
        }
    }

    #[test]
    fn mount_paths_come_from_the_literal_prefix_of_file_grants() {
        assert_eq!(
            grant_mount_path("file:///app/data/**").as_deref(),
            Some("/app/data")
        );
        assert_eq!(
            grant_mount_path("file:///app/data/**/*").as_deref(),
            Some("/app/data")
        );
        assert_eq!(grant_mount_path("file:///app/*/x").as_deref(), Some("/app"));
        assert_eq!(
            grant_mount_path("file:///app/data/report.csv").as_deref(),
            Some("/app/data")
        );
        assert_eq!(
            grant_mount_path("file:///app/data/report-*.csv").as_deref(),
            Some("/app/data"),
            "a wildcard mid-segment trims back to the directory"
        );
        assert_eq!(grant_mount_path("file:///*.txt").as_deref(), Some("/"));
        assert_eq!(grant_mount_path("https://api.example.com/**"), None);
    }

    #[test]
    fn nested_mounts_collapse_into_their_parent() {
        let mut m = BTreeMap::new();
        m.insert("/app/data".to_owned(), BTreeSet::from(["a".to_owned()]));
        m.insert(
            "/app/data/reports".to_owned(),
            BTreeSet::from(["b".to_owned()]),
        );
        m.insert("/srv/x".to_owned(), BTreeSet::from(["c".to_owned()]));
        let out = collapse_nested(m);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].container_path, "/app/data");
        assert_eq!(out[0].used_by, ["a", "b"]);
    }

    mod with_store {
        use super::super::*;
        use async_trait::async_trait;
        use realm_core::model::*;
        use realm_store::{RealmStore, Result};

        struct Store;

        fn elemental(slug: &str, model: Option<&str>, tools: &[&str]) -> ElementalDefinition {
            ElementalDefinition {
                id: uuid::Uuid::nil(),
                slug: slug.into(),
                name: slug.into(),
                description: None,
                status: "active".into(),
                capabilities: serde_json::json!([]),
                specialization: serde_json::json!({}),
                personality: serde_json::json!({}),
                mcp_tools: tools.iter().map(|t| t.to_string()).collect(),
                tool_permissions: serde_json::json!({}),
                llm_config: LlmConfig {
                    provider: model.map(|_| "ollama".into()),
                    model: model.map(Into::into),
                    ..Default::default()
                },
                realm_access: RealmAccess {
                    bound_realm_id: Some("r".into()),
                    current_realm_id: None,
                },
                prompt_config: None,
                resource_access: Some(ResourceAccess {
                    allowed_locations: vec!["file:///app/data/report-*.csv".into()],
                    ..Default::default()
                }),
                version: 1,
            }
        }

        #[async_trait]
        impl RealmStore for Store {
            async fn realm(&self, slug: &str) -> Result<Option<Realm>> {
                Ok(Some(Realm {
                    id: uuid::Uuid::nil(),
                    slug: slug.into(),
                    name: slug.into(),
                    description: None,
                    realm_type: "collaborative".into(),
                    status: "active".into(),
                    configuration: serde_json::json!({}),
                    prompt_layer: None,
                    mcp_servers: vec!["gh".into(), "internal".into(), "ghost".into()],
                }))
            }
            async fn elementals_for_realm(&self, _: &str) -> Result<Vec<ElementalDefinition>> {
                Ok(vec![
                    elemental("writer", Some("gemma4:31b"), &["gh:get_*", "internal:*"]),
                    elemental("broken", None, &[]),
                ])
            }
            async fn model_configuration(&self, _: &str) -> Result<Option<ModelConfiguration>> {
                Ok(None)
            }
            async fn user_by_oidc(&self, _: &str, _: &str) -> Result<Option<UserRecord>> {
                Ok(None)
            }
            async fn assumable_druids(&self, _: &UserRecord) -> Result<Vec<DruidDefinition>> {
                Ok(vec![])
            }
            async fn ping(&self) -> Result<()> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn generation_keeps_central_credentials_central_and_reports_unknowns() {
            let file: ServersFile = serde_json::from_value(serde_json::json!({
                "servers": {
                    "gh": { "transport": "sse", "baseUrl": "https://api.githubcopilot.com/mcp/",
                            "authentication": { "type": "bearer", "envVar": "GH_TOKEN" } },
                    "internal": { "transport": "http", "baseUrl": "http://druids-mcp:3003/mcp",
                                  "authentication": { "type": "bearer", "envVar": "INTERNAL_TOKEN" } }
                }
            }))
            .unwrap();
            let m = generate(&Store, "r", Some(&file)).await.unwrap();

            let secrets: Vec<_> = m.secrets.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(
                secrets,
                ["GH_TOKEN"],
                "the central server's credential stays central"
            );
            let internal = m.mcp_servers.iter().find(|s| s.id == "internal").unwrap();
            assert_eq!(internal.locality, Locality::Central);
            assert!(
                m.problems.iter().any(|p| p.contains("`ghost`")),
                "{:?}",
                m.problems
            );
            assert!(
                m.problems.iter().any(|p| p.contains("`broken`")),
                "{:?}",
                m.problems
            );
            assert_eq!(m.models.len(), 1);
            assert_eq!(m.paths[0].container_path, "/app/data");
        }
    }
}
