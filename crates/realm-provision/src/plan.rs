//! Reconcile planning: desired state (manifest) vs what this node has applied
//! (lock file) and what it can observe, sorted into the classes of DESIGN §8.5.

use std::collections::HashSet;

use crate::{
    manifest::{Locality, RealmManifest},
    state::Lock,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Refuses to proceed (e.g. unsupported rules version).
    Blocking,
    /// Needs the operator: a secret, a host path, an endpoint.
    NeedsInput,
    /// Applied after the plan is shown (e.g. pull a model).
    Automatic,
    /// Something applied before is no longer required.
    Removal,
    /// Already in place.
    Satisfied,
}

impl Class {
    pub fn label(self) -> &'static str {
        match self {
            Class::Blocking => "blocking",
            Class::NeedsInput => "needs input",
            Class::Automatic => "automatic",
            Class::Removal => "removal",
            Class::Satisfied => "ok",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    PullModel { model: String },
    ProvideSecret { name: String, description: String },
    MapMount { container_path: String },
    ProvideEndpoint { server: String },
    RemoveSecret { name: String },
    RemoveMount { container_path: String },
    RemoveEndpoint { server: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    pub class: Class,
    pub action: Action,
    pub summary: String,
}

/// What the node can see right now.
#[derive(Debug, Clone)]
pub struct Observation {
    /// Models in the native Ollama (`Err` = unreachable, with the reason).
    pub ollama_models: std::result::Result<HashSet<String>, String>,
    /// Names of secrets available (environment or secrets file).
    pub secrets_present: HashSet<String>,
    /// This build's version (`CARGO_PKG_VERSION`).
    pub agentrealm_version: String,
    /// Rules versions this build conforms to.
    pub supported_rules: Vec<u32>,
    /// Container paths whose recorded host source doesn't exist (native
    /// runs only; a container can't see host paths).
    pub missing_mount_sources: HashSet<String>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub realm: String,
    pub manifest_hash: String,
    /// `None` when nothing was applied yet (first install).
    pub lock_hash: Option<String>,
    pub items: Vec<PlanItem>,
}

impl Plan {
    pub fn has(&self, class: Class) -> bool {
        self.items.iter().any(|i| i.class == class)
    }

    pub fn of(&self, class: Class) -> impl Iterator<Item = &PlanItem> {
        self.items.iter().filter(move |i| i.class == class)
    }

    /// The manifest changed since it was last applied.
    pub fn drifted(&self) -> bool {
        self.lock_hash
            .as_deref()
            .is_some_and(|h| h != self.manifest_hash)
    }

    /// Nothing to do and nothing missing.
    pub fn is_satisfied(&self) -> bool {
        self.items.iter().all(|i| i.class == Class::Satisfied)
            && self.lock_hash.as_deref() == Some(self.manifest_hash.as_str())
    }
}

/// Ollama names models `name:tag`; an untagged name means `:latest`.
pub fn ollama_name(model: &str) -> String {
    if model.contains(':') {
        model.to_owned()
    } else {
        format!("{model}:latest")
    }
}

fn version_tuple(v: &str) -> Vec<u64> {
    v.split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

pub fn plan(m: &RealmManifest, lock: Option<&Lock>, obs: &Observation) -> Plan {
    let item = |class, action, summary: String| PlanItem {
        class,
        action,
        summary,
    };
    let mut items = Vec::new();

    // Blocking: requirements that could not be determined.
    for problem in &m.problems {
        items.push(item(Class::Blocking, Action::None, problem.clone()));
    }

    // Blocking: rules and software versions.
    if !obs.supported_rules.contains(&m.permission_rules_version) {
        items.push(item(
            Class::Blocking,
            Action::None,
            format!(
                "permission rules v{} not supported by this agentrealm (supports {:?}); upgrade agentrealm",
                m.permission_rules_version, obs.supported_rules
            ),
        ));
    }
    if let Some(min) = &m.min_agentrealm_version
        && version_tuple(&obs.agentrealm_version) < version_tuple(min)
    {
        items.push(item(
            Class::Blocking,
            Action::None,
            format!(
                "requires agentrealm >= {min} (this is {}); upgrade agentrealm",
                obs.agentrealm_version
            ),
        ));
    }

    // Models.
    for model in &m.models {
        let users = model.used_by.join(", ");
        if !model.is_ollama() {
            items.push(item(
                Class::Satisfied,
                Action::None,
                format!(
                    "model {} via {} (key checked below; used by {users})",
                    model.model, model.provider
                ),
            ));
            continue;
        }
        match &obs.ollama_models {
            Ok(present) if present.contains(&ollama_name(&model.model)) => items.push(item(
                Class::Satisfied,
                Action::None,
                format!("model {} present in Ollama (used by {users})", model.model),
            )),
            Ok(_) => items.push(item(
                Class::Automatic,
                Action::PullModel {
                    model: model.model.clone(),
                },
                format!("pull model {} into Ollama (used by {users})", model.model),
            )),
            Err(why) => items.push(item(
                Class::Blocking,
                Action::None,
                format!(
                    "Ollama unreachable ({why}); needed for model {}",
                    model.model
                ),
            )),
        }
    }

    // Secrets.
    for s in &m.secrets {
        if obs.secrets_present.contains(&s.name) {
            items.push(item(
                Class::Satisfied,
                Action::None,
                format!("secret {} set", s.name),
            ));
        } else {
            items.push(item(
                Class::NeedsInput,
                Action::ProvideSecret {
                    name: s.name.clone(),
                    description: s.description.clone(),
                },
                format!("secret {}: {}", s.name, s.description),
            ));
        }
    }

    // Paths to mount.
    for p in &m.paths {
        match lock.and_then(|l| l.mounts.get(&p.container_path)) {
            // A recorded source that doesn't exist isn't satisfied: ask again
            // (the recorded value is offered as the default).
            Some(host) if obs.missing_mount_sources.contains(&p.container_path) => {
                items.push(item(
                    Class::NeedsInput,
                    Action::MapMount {
                        container_path: p.container_path.clone(),
                    },
                    format!(
                        "directory on this machine to mount at {} (recorded {host} does not exist)",
                        p.container_path
                    ),
                ))
            }
            Some(host) => items.push(item(
                Class::Satisfied,
                Action::None,
                format!("{} mapped to {host}", p.container_path),
            )),
            None => items.push(item(
                Class::NeedsInput,
                Action::MapMount {
                    container_path: p.container_path.clone(),
                },
                format!(
                    "directory on this machine to mount at {} (used by {})",
                    p.container_path,
                    p.used_by.join(", ")
                ),
            )),
        }
    }

    // MCP servers.
    for s in &m.mcp_servers {
        let note = if s.locality_inferred {
            " (locality inferred)"
        } else {
            ""
        };
        match s.locality {
            Locality::Anywhere => items.push(item(
                Class::Satisfied,
                Action::None,
                format!(
                    "server {} reached directly at {}{note}",
                    s.id,
                    s.base_url.as_deref().unwrap_or("?")
                ),
            )),
            Locality::Central => items.push(item(
                Class::Satisfied,
                Action::None,
                format!("server {} reached via the druids MCP gateway{note}", s.id),
            )),
            Locality::Node => match lock.and_then(|l| l.server_endpoints.get(&s.id)) {
                Some(url) => items.push(item(
                    Class::Satisfied,
                    Action::None,
                    format!("node-local server {} at {url}", s.id),
                )),
                None => items.push(item(
                    Class::NeedsInput,
                    Action::ProvideEndpoint {
                        server: s.id.clone(),
                    },
                    format!(
                        "endpoint of the node-local server {} (run it on this node; automated install comes later)",
                        s.id
                    ),
                )),
            },
        }
    }

    // Removals: applied before, no longer required.
    if let Some(lock) = lock {
        let wanted_secrets: HashSet<&str> = m.secrets.iter().map(|s| s.name.as_str()).collect();
        for name in lock
            .secrets
            .iter()
            .filter(|n| !wanted_secrets.contains(n.as_str()))
        {
            items.push(item(
                Class::Removal,
                Action::RemoveSecret { name: name.clone() },
                format!("secret {name} no longer required"),
            ));
        }
        let wanted_paths: HashSet<&str> =
            m.paths.iter().map(|p| p.container_path.as_str()).collect();
        for path in lock
            .mounts
            .keys()
            .filter(|p| !wanted_paths.contains(p.as_str()))
        {
            items.push(item(
                Class::Removal,
                Action::RemoveMount {
                    container_path: path.clone(),
                },
                format!("mount {path} no longer required"),
            ));
        }
        let wanted_servers: HashSet<&str> = m
            .mcp_servers
            .iter()
            .filter(|s| s.locality == Locality::Node)
            .map(|s| s.id.as_str())
            .collect();
        for id in lock
            .server_endpoints
            .keys()
            .filter(|i| !wanted_servers.contains(i.as_str()))
        {
            items.push(item(
                Class::Removal,
                Action::RemoveEndpoint { server: id.clone() },
                format!("node-local server {id} no longer required"),
            ));
        }
    }

    items.sort_by_key(|i| i.class);
    Plan {
        realm: m.realm.clone(),
        manifest_hash: m.content_hash(),
        lock_hash: lock.map(|l| l.manifest_hash.clone()),
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::*;

    fn manifest() -> RealmManifest {
        RealmManifest {
            schema_version: MANIFEST_SCHEMA,
            realm: "r".into(),
            source: String::new(),
            permission_rules_version: 1,
            min_agentrealm_version: None,
            policy: PolicySettings::default(),
            mcp_servers: vec![
                ServerRequirement {
                    id: "github".into(),
                    name: "GitHub".into(),
                    transport: "sse".into(),
                    base_url: Some("https://api.githubcopilot.com/mcp/".into()),
                    locality: Locality::Anywhere,
                    locality_inferred: true,
                    used_by: vec!["e".into()],
                },
                ServerRequirement {
                    id: "files".into(),
                    name: "Files".into(),
                    transport: "http".into(),
                    base_url: None,
                    locality: Locality::Node,
                    locality_inferred: false,
                    used_by: vec!["e".into()],
                },
            ],
            models: vec![ModelRequirement {
                provider: "ollama".into(),
                model: "gemma4:31b".into(),
                used_by: vec!["e".into()],
            }],
            secrets: vec![SecretRequirement {
                name: "GITHUB_TOKEN".into(),
                description: "credential for MCP server `github`".into(),
                used_by: vec!["e".into()],
            }],
            paths: vec![PathRequirement {
                container_path: "/app/data".into(),
                used_by: vec!["e".into()],
            }],
            problems: vec![],
            warnings: vec![],
        }
    }

    fn obs(models: &[&str], secrets: &[&str]) -> Observation {
        Observation {
            ollama_models: Ok(models.iter().map(|m| m.to_string()).collect()),
            secrets_present: secrets.iter().map(|s| s.to_string()).collect(),
            agentrealm_version: "0.1.0".into(),
            supported_rules: vec![1],
            missing_mount_sources: HashSet::new(),
        }
    }

    fn classes(p: &Plan) -> Vec<(Class, Action)> {
        p.items
            .iter()
            .filter(|i| i.class != Class::Satisfied)
            .map(|i| (i.class, i.action.clone()))
            .collect()
    }

    #[test]
    fn first_install_needs_inputs_and_pulls() {
        let p = plan(&manifest(), None, &obs(&[], &[]));
        assert_eq!(
            classes(&p),
            vec![
                (
                    Class::NeedsInput,
                    Action::ProvideSecret {
                        name: "GITHUB_TOKEN".into(),
                        description: "credential for MCP server `github`".into()
                    }
                ),
                (
                    Class::NeedsInput,
                    Action::MapMount {
                        container_path: "/app/data".into()
                    }
                ),
                (
                    Class::NeedsInput,
                    Action::ProvideEndpoint {
                        server: "files".into()
                    }
                ),
                (
                    Class::Automatic,
                    Action::PullModel {
                        model: "gemma4:31b".into()
                    }
                ),
            ]
        );
        assert!(!p.drifted() && !p.is_satisfied());
    }

    #[test]
    fn applied_state_is_satisfied_and_changes_are_drift() {
        let m = manifest();
        let mut lock = Lock {
            realm: "r".into(),
            manifest_hash: m.content_hash(),
            ..Default::default()
        };
        lock.mounts.insert("/app/data".into(), "/srv/data".into());
        lock.server_endpoints
            .insert("files".into(), "http://localhost:9000/mcp".into());
        lock.secrets.insert("GITHUB_TOKEN".into());
        let o = obs(&["gemma4:31b"], &["GITHUB_TOKEN"]);
        assert!(plan(&m, Some(&lock), &o).is_satisfied());

        // The deployment drops the node-local server and the mount.
        let mut m2 = m.clone();
        m2.mcp_servers.retain(|s| s.id != "files");
        m2.paths.clear();
        let p = plan(&m2, Some(&lock), &o);
        assert!(p.drifted());
        assert_eq!(
            classes(&p),
            vec![
                (
                    Class::Removal,
                    Action::RemoveMount {
                        container_path: "/app/data".into()
                    }
                ),
                (
                    Class::Removal,
                    Action::RemoveEndpoint {
                        server: "files".into()
                    }
                ),
            ]
        );
    }

    #[test]
    fn a_recorded_mount_whose_source_is_missing_is_asked_again() {
        let m = manifest();
        let mut lock = Lock {
            realm: "r".into(),
            manifest_hash: m.content_hash(),
            ..Default::default()
        };
        lock.mounts.insert("/app/data".into(), "/typo/path".into());
        let mut o = obs(&["gemma4:31b"], &["GITHUB_TOKEN"]);
        o.missing_mount_sources.insert("/app/data".into());
        let p = plan(&m, Some(&lock), &o);
        let item = p
            .of(Class::NeedsInput)
            .find(|i| matches!(&i.action, Action::MapMount { .. }))
            .expect("the mount is asked again");
        assert!(
            item.summary.contains("/typo/path does not exist"),
            "{}",
            item.summary
        );
    }

    #[test]
    fn unsupported_rules_or_old_software_block() {
        let mut m = manifest();
        m.permission_rules_version = 2;
        m.min_agentrealm_version = Some("0.2.0".into());
        let p = plan(&m, None, &obs(&["gemma4:31b"], &["GITHUB_TOKEN"]));
        assert_eq!(p.of(Class::Blocking).count(), 2);
    }

    #[test]
    fn unresolved_requirements_block_instead_of_becoming_removals() {
        let m = manifest();
        let mut lock = Lock {
            realm: "r".into(),
            manifest_hash: m.content_hash(),
            ..Default::default()
        };
        lock.secrets.insert("GITHUB_TOKEN".into());
        // The servers file went missing, so the server's definition is unknown.
        let mut m2 = m.clone();
        m2.mcp_servers.clear();
        m2.secrets.clear();
        m2.problems
            .push("MCP server `github` is bound to the realm but not defined".into());
        let p = plan(&m2, Some(&lock), &obs(&["gemma4:31b"], &["GITHUB_TOKEN"]));
        assert!(
            p.has(Class::Blocking),
            "unknown requirements block the plan"
        );
    }

    #[test]
    fn unreachable_ollama_blocks_and_tags_default_to_latest() {
        let mut o = obs(&[], &[]);
        o.ollama_models = Err("connection refused".into());
        assert!(plan(&manifest(), None, &o).has(Class::Blocking));
        assert_eq!(ollama_name("llama3"), "llama3:latest");
        assert_eq!(ollama_name("gemma4:31b"), "gemma4:31b");
    }
}
