//! Observe → plan → gather → apply → verify against this node (DESIGN §8.5).

use std::{
    collections::{BTreeMap, HashSet},
    io::{BufRead, Write},
    path::Path,
};

use serde::Deserialize;

use crate::{
    ProvisionError, Result,
    manifest::{Locality, RealmManifest},
    plan::{self, Action, Class, Observation, Plan, ollama_name},
    state::{Lock, NodeState, now},
};

/// Operator inputs: interactive answers or an answers file (TOML):
///
/// ```toml
/// [secrets]
/// GITHUB_TOKEN = "…"
/// [mounts]
/// "/app/data" = "/srv/realm-data"
/// [endpoints]
/// files = "http://localhost:9000/mcp"
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Answers {
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    #[serde(default)]
    pub mounts: BTreeMap<String, String>,
    #[serde(default)]
    pub endpoints: BTreeMap<String, String>,
}

impl Answers {
    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let answers: Answers =
            toml::from_str(&text).map_err(|e| ProvisionError::Answers(e.to_string()))?;
        Ok(answers.normalized())
    }

    /// Blank values are not answers: drop them (and trim paths/URLs).
    pub fn normalized(mut self) -> Self {
        self.secrets.retain(|_, v| !v.trim().is_empty());
        for map in [&mut self.mounts, &mut self.endpoints] {
            map.retain(|_, v| !v.trim().is_empty());
            for v in map.values_mut() {
                *v = v.trim().to_owned();
            }
        }
        self
    }

    /// True when nothing was supplied.
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty() && self.mounts.is_empty() && self.endpoints.is_empty()
    }

    fn answers(&self, action: &Action) -> bool {
        let given = |v: Option<&String>| v.is_some_and(|v| !v.trim().is_empty());
        match action {
            Action::ProvideSecret { name, .. } => given(self.secrets.get(name)),
            Action::MapMount { container_path } => given(self.mounts.get(container_path)),
            Action::ProvideEndpoint { server } => given(self.endpoints.get(server)),
            _ => true,
        }
    }

    /// Ask the operator for every needed input not already answered. Secrets
    /// are read without echo; mounts and endpoints offer `defaults` (Enter
    /// accepts).
    pub fn gather_interactively(&mut self, plan: &Plan, defaults: &Defaults) -> Result<()> {
        for item in plan.of(Class::NeedsInput) {
            if self.answers(&item.action) {
                continue;
            }
            match &item.action {
                Action::ProvideSecret { name, description } => {
                    let v = rpassword::prompt_password(format!("  {name} ({description}): "))?;
                    if !v.is_empty() {
                        self.secrets.insert(name.clone(), v);
                    }
                }
                Action::MapMount { container_path } => {
                    let d = defaults.mounts.get(container_path);
                    if let Some(v) = prompt_line(&mount_label(container_path), d)? {
                        self.mounts.insert(container_path.clone(), v);
                    }
                }
                Action::ProvideEndpoint { server } => {
                    let d = defaults.endpoints.get(server);
                    let label = format!("  endpoint URL of node-local server {server}");
                    if let Some(v) = prompt_line(&label, d)? {
                        self.endpoints.insert(server.clone(), v);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// `--reconfigure`: ask for every input the realm needs, offering the
    /// current value (or the default) so Enter keeps it.
    pub fn gather_reconfigure(&mut self, m: &RealmManifest, defaults: &Defaults) -> Result<()> {
        for p in &m.paths {
            let d = defaults.mounts.get(&p.container_path);
            if let Some(v) = prompt_line(&mount_label(&p.container_path), d)? {
                self.mounts.insert(p.container_path.clone(), v);
            }
        }
        for s in m
            .mcp_servers
            .iter()
            .filter(|s| s.locality == Locality::Node)
        {
            let d = defaults.endpoints.get(&s.id);
            let label = format!("  endpoint URL of node-local server {}", s.id);
            if let Some(v) = prompt_line(&label, d)? {
                self.endpoints.insert(s.id.clone(), v);
            }
        }
        for s in &m.secrets {
            let v = rpassword::prompt_password(format!(
                "  {} ({}) [Enter keeps the current value]: ",
                s.name, s.description
            ))?;
            if !v.is_empty() {
                self.secrets.insert(s.name.clone(), v);
            }
        }
        Ok(())
    }

    /// Fill unanswered mount inputs from `defaults` (headless runs).
    pub fn fill_mount_defaults(&mut self, plan: &Plan, defaults: &Defaults) {
        for item in plan.of(Class::NeedsInput) {
            if let Action::MapMount { container_path } = &item.action
                && !self.answers(&item.action)
                && let Some(d) = defaults.mounts.get(container_path)
            {
                self.mounts.insert(container_path.clone(), d.clone());
            }
        }
    }
}

/// Values offered when asking for inputs: what's recorded, else a sensible
/// default.
#[derive(Debug, Clone, Default)]
pub struct Defaults {
    pub mounts: BTreeMap<String, String>,
    pub endpoints: BTreeMap<String, String>,
}

fn mount_label(container_path: &str) -> String {
    format!("  directory on this machine to mount at {container_path}")
}

/// Prompt for a line, showing `default` in brackets; empty input takes the
/// default. `None` when there's neither an answer nor a default.
fn prompt_line(label: &str, default: Option<&String>) -> Result<Option<String>> {
    match default {
        Some(d) => print!("{label} [{d}]: "),
        None => print!("{label}: "),
    }
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    let s = s.trim();
    Ok(if s.is_empty() {
        default.cloned()
    } else {
        Some(s.to_owned())
    })
}

/// Two container→host mappings conflict when their container paths are equal
/// or nested but their host sources aren't the same subtree.
pub fn mounts_conflict(a_path: &str, a_host: &str, b_path: &str, b_host: &str) -> bool {
    let trim = |s: &str| s.trim_end_matches('/').to_owned();
    let (a_path, a_host, b_path, b_host) = (trim(a_path), trim(a_host), trim(b_path), trim(b_host));
    let nested = |parent: &str, child: &str| {
        child
            .strip_prefix(parent)
            .filter(|rest| rest.starts_with('/'))
            .map(str::to_owned)
    };
    if a_path == b_path {
        return a_host != b_host;
    }
    if let Some(rest) = nested(&a_path, &b_path) {
        return b_host != format!("{a_host}{rest}");
    }
    if let Some(rest) = nested(&b_path, &a_path) {
        return a_host != format!("{b_host}{rest}");
    }
    false
}

/// True inside the agentrealm image (`AGENTREALM_IN_CONTAINER=1`) or any
/// Docker container.
pub fn running_in_container() -> bool {
    std::env::var("AGENTREALM_IN_CONTAINER").is_ok_and(|v| v == "1")
        || Path::new("/.dockerenv").exists()
}

#[derive(Debug, Deserialize)]
struct Tags {
    #[serde(default)]
    models: Vec<TagModel>,
}

#[derive(Debug, Deserialize)]
struct TagModel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct PullLine {
    status: Option<String>,
    error: Option<String>,
}

/// One verification check.
#[derive(Debug, Clone)]
pub struct Check {
    pub ok: bool,
    pub summary: String,
}

pub struct Provisioner {
    state: NodeState,
    ollama_url: String,
    http: reqwest::Client,
}

impl Provisioner {
    pub fn new(state: NodeState, ollama_url: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(5))
            .build()?;
        Ok(Self {
            state,
            ollama_url: ollama_url.into().trim_end_matches('/').to_owned(),
            http,
        })
    }

    pub fn state(&self) -> &NodeState {
        &self.state
    }

    /// `OLLAMA_API_KEY` from the environment, else from provisioned secrets,
    /// as the runtime resolves it. Sent only to Ollama, never to MCP probes.
    fn ollama_key(&self) -> Option<String> {
        std::env::var("OLLAMA_API_KEY")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                self.state
                    .load_secrets()
                    .ok()?
                    .remove("OLLAMA_API_KEY")
                    .filter(|v| !v.is_empty())
            })
    }

    fn ollama(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.ollama_key() {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
    }

    async fn ollama_models(&self) -> std::result::Result<HashSet<String>, String> {
        let resp = self
            .ollama(self.http.get(format!("{}/api/tags", self.ollama_url)))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("{}: {e}", self.ollama_url))?;
        let tags: Tags = resp.json().await.map_err(|e| e.to_string())?;
        Ok(tags.models.into_iter().map(|m| m.name).collect())
    }

    /// Defaults for this realm's inputs: recorded values first; for mounts
    /// otherwise `<state_dir>/realms/<realm>/mounts<container path>`
    /// (native runs only: a container can't choose host paths).
    pub fn defaults(&self, m: &RealmManifest, lock: Option<&Lock>) -> Defaults {
        let mut d = Defaults::default();
        for p in &m.paths {
            let recorded = lock.and_then(|l| l.mounts.get(&p.container_path)).cloned();
            let suggested = (!running_in_container()).then(|| {
                let mut path = self
                    .state
                    .dir()
                    .join("realms")
                    .join(&m.realm)
                    .join("mounts");
                for part in p.container_path.split('/').filter(|s| !s.is_empty()) {
                    path.push(part);
                }
                path.to_string_lossy().to_string()
            });
            if let Some(v) = recorded.or(suggested) {
                d.mounts.insert(p.container_path.clone(), v);
            }
        }
        if let Some(lock) = lock {
            d.endpoints = lock.server_endpoints.clone();
        }
        d
    }

    pub async fn observe(&self, m: &RealmManifest) -> Result<Observation> {
        // Recorded mount sources that don't exist (natively visible only).
        let missing_mount_sources = match self.state.load_lock(&m.realm)? {
            Some(lock) if !running_in_container() => lock
                .mounts
                .iter()
                .filter(|(_, host)| !Path::new(host).is_dir())
                .map(|(c, _)| c.clone())
                .collect(),
            _ => HashSet::new(),
        };
        let stored = self.state.load_secrets()?;
        let secrets_present = m
            .secrets
            .iter()
            .map(|s| s.name.clone())
            .filter(|n| {
                std::env::var(n).is_ok_and(|v| !v.is_empty())
                    || stored.get(n).is_some_and(|v| !v.is_empty())
            })
            .collect();
        let needs_ollama = m.models.iter().any(|m| m.is_ollama());
        Ok(Observation {
            ollama_models: if needs_ollama {
                self.ollama_models().await
            } else {
                Ok(HashSet::new())
            },
            secrets_present,
            agentrealm_version: env!("CARGO_PKG_VERSION").to_owned(),
            supported_rules: realm_policy::conformance::SUPPORTED_VERSIONS.to_vec(),
            missing_mount_sources,
        })
    }

    pub async fn plan(&self, m: &RealmManifest) -> Result<(Plan, Option<Lock>)> {
        let lock = self.state.load_lock(&m.realm)?;
        let obs = self.observe(m).await?;
        Ok((plan::plan(m, lock.as_ref(), &obs), lock))
    }

    async fn pull(&self, model: &str, progress: &mut dyn FnMut(String)) -> Result<()> {
        let mut resp = self
            .ollama(self.http.post(format!("{}/api/pull", self.ollama_url)))
            .json(&serde_json::json!({ "model": model, "stream": true }))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(ProvisionError::Ollama(format!(
                "pull {model}: HTTP {}",
                resp.status()
            )));
        }
        let mut buf = Vec::new();
        let mut last = String::new();
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let Ok(l) = serde_json::from_slice::<PullLine>(&line) else {
                    continue;
                };
                if let Some(err) = l.error {
                    return Err(ProvisionError::Ollama(format!("pull {model}: {err}")));
                }
                if let Some(status) = l.status
                    && status != last
                {
                    progress(format!("{model}: {status}"));
                    last = status;
                }
            }
        }
        Ok(())
    }

    /// Apply a plan. Every needs-input item must be answered; blocking items
    /// refuse. Returns the new lock, already saved.
    pub async fn apply(
        &self,
        m: &RealmManifest,
        plan: &Plan,
        answers: &Answers,
        progress: &mut dyn FnMut(String),
    ) -> Result<Lock> {
        // One reconciler at a time on this node, across processes.
        let _guard = self.state.lock_node()?;
        let answers = answers.clone().normalized();
        for (name, value) in &answers.secrets {
            crate::state::validate_secret(name, value)?;
        }
        // The plan was made before taking the lock; another reconciliation
        // may have changed what's applied or observable since. Re-plan under
        // the lock and refuse a changed plan so the operator can review it.
        let current = self.state.load_lock(&m.realm)?;
        let fresh = plan::plan(m, current.as_ref(), &self.observe(m).await?);
        if fresh.items != plan.items || fresh.lock_hash != plan.lock_hash {
            return Err(ProvisionError::PlanChanged);
        }
        let blocked: Vec<String> = plan
            .of(Class::Blocking)
            .map(|i| i.summary.clone())
            .collect();
        if !blocked.is_empty() {
            return Err(ProvisionError::Blocked(blocked));
        }
        let missing: Vec<String> = plan
            .of(Class::NeedsInput)
            .filter(|i| !answers.answers(&i.action))
            .map(|i| i.summary.clone())
            .collect();
        if !missing.is_empty() {
            return Err(ProvisionError::MissingInput(missing));
        }

        // Other realms' applied state, read under the node lock.
        let others: Vec<Lock> = self
            .state
            .locked_realms()
            .into_iter()
            .filter(|r| r != &m.realm)
            .filter_map(|r| self.state.load_lock(&r).ok().flatten())
            .collect();
        let mut lock = self.state.load_lock(&m.realm)?.unwrap_or_default();

        // Refuse conflicting mounts before changing anything: the same or a
        // nested container path must point into the same host subtree, or one
        // realm's bind mount would shadow another's data.
        for p in &m.paths {
            let host = answers
                .mounts
                .get(&p.container_path)
                .or(lock.mounts.get(&p.container_path));
            let Some(host) = host else { continue };
            for other in &others {
                for (other_path, other_host) in &other.mounts {
                    if mounts_conflict(&p.container_path, host, other_path, other_host) {
                        return Err(ProvisionError::Conflict(format!(
                            "{} → {host} here conflicts with {other_path} → {other_host} for realm \
                             `{}`: overlapping container paths must map to the same host subtree \
                             (separate realms by path, e.g. /app/data/<realm>)",
                            p.container_path, other.realm
                        )));
                    }
                }
            }
        }

        // Create host directories for the mounts being set, so a new path
        // just works (natively; a container can't create host paths).
        if !running_in_container() {
            for (container, host) in &answers.mounts {
                if !Path::new(host).exists() {
                    std::fs::create_dir_all(host).map_err(|e| {
                        ProvisionError::Input(format!(
                            "cannot create {host} (for {container}): {e}. Choose a directory \
                             on this machine you can write to (agentrealm upgrade {} --reconfigure)",
                            m.realm
                        ))
                    })?;
                    progress(format!("created {host} for {container}"));
                }
            }
        }

        for item in plan.of(Class::Automatic) {
            if let Action::PullModel { model } = &item.action {
                progress(format!("pulling {model}…"));
                self.pull(model, progress).await?;
            }
        }

        let mut secret_updates: BTreeMap<String, Option<String>> = answers
            .secrets
            .iter()
            .map(|(k, v)| (k.clone(), Some(v.clone())))
            .collect();
        for item in plan.of(Class::Removal) {
            match &item.action {
                Action::RemoveSecret { name } => {
                    lock.secrets.remove(name);
                    // Secrets are node-wide: keep the value while another
                    // realm still requires it.
                    if others.iter().any(|o| o.secrets.contains(name)) {
                        progress(format!(
                            "keeping secret {name}: still required by another realm"
                        ));
                    } else {
                        secret_updates.insert(name.clone(), None);
                    }
                }
                Action::RemoveMount { container_path } => {
                    lock.mounts.remove(container_path);
                }
                Action::RemoveEndpoint { server } => {
                    lock.server_endpoints.remove(server);
                }
                _ => {}
            }
        }
        self.state.update_secrets(&secret_updates)?;

        lock.realm = m.realm.clone();
        lock.manifest_hash = m.content_hash();
        lock.schema_version = m.schema_version;
        lock.permission_rules_version = m.permission_rules_version;
        lock.applied_at = now();
        lock.secrets
            .extend(m.secrets.iter().map(|s| s.name.clone()));
        lock.models = m.models.iter().map(|m| m.key()).collect();
        for p in &m.paths {
            if let Some(host) = answers.mounts.get(&p.container_path) {
                lock.mounts.insert(p.container_path.clone(), host.clone());
            }
        }
        for s in m
            .mcp_servers
            .iter()
            .filter(|s| s.locality == Locality::Node)
        {
            if let Some(url) = answers.endpoints.get(&s.id) {
                lock.server_endpoints.insert(s.id.clone(), url.clone());
            }
        }
        self.state.save_lock(&lock)?;
        self.write_compose_override()?;
        Ok(lock)
    }

    /// `compose.override.yml` in the state directory: the volume mounts of
    /// every installed realm, for `docker compose -f docker-compose.yml -f …`.
    pub fn write_compose_override(&self) -> Result<()> {
        let mut mounts: BTreeMap<String, String> = BTreeMap::new();
        for realm in self.state.locked_realms() {
            if let Some(lock) = self.state.load_lock(&realm)? {
                mounts.extend(lock.mounts);
            }
        }
        let mut yaml = String::from(
            "# Generated by `agentrealm install/upgrade`. Do not edit.\n\
             # Use with: docker compose -f docker-compose.yml -f <this file> up -d\n\
             services:\n  agentrealm:\n",
        );
        if mounts.is_empty() {
            yaml.push_str("    volumes: []\n");
        } else {
            // Long form: no ':' parsing. JSON strings are valid YAML
            // double-quoted scalars; '$' is doubled so Compose doesn't
            // interpolate it.
            let quote = |v: &str| serde_json::to_string(&v.replace('$', "$$")).unwrap_or_default();
            yaml.push_str("    volumes:\n");
            for (container, host) in &mounts {
                yaml.push_str(&format!(
                    "      - type: bind\n        source: {}\n        target: {}\n",
                    quote(host),
                    quote(container)
                ));
            }
        }
        let path = self.state.dir().join("compose.override.yml");
        std::fs::create_dir_all(self.state.dir())?;
        std::fs::write(path, yaml)?;
        Ok(())
    }

    /// Verify the applied state: rules self-test, models, secrets, mounts and
    /// server reachability.
    pub async fn verify(&self, m: &RealmManifest, lock: &Lock) -> Result<Vec<Check>> {
        let mut checks = Vec::new();
        let mut check = |ok: bool, summary: String| checks.push(Check { ok, summary });

        // Rules: version handshake and conformance self-test. Until the
        // deployment serves its own vectors (#143), this runs the bundled copy.
        let supported = realm_policy::conformance::SUPPORTED_VERSIONS;
        check(
            supported.contains(&m.permission_rules_version),
            format!("permission rules v{} supported", m.permission_rules_version),
        );
        match realm_policy::conformance::run(realm_policy::conformance::BUNDLED_VECTORS) {
            Ok(r) => check(
                r.passed(),
                format!(
                    "rules self-test: {}/{} vectors pass (bundled v{})",
                    r.cases - r.failures.len(),
                    r.cases,
                    r.version
                ),
            ),
            Err(e) => check(false, format!("rules self-test could not run: {e}")),
        }

        let models = self.ollama_models().await;
        for model in m.models.iter().filter(|m| m.is_ollama()) {
            let ok = models
                .as_ref()
                .is_ok_and(|present| present.contains(&ollama_name(&model.model)));
            check(ok, format!("model {} in Ollama", model.model));
        }

        let obs = self.observe(m).await?;
        for s in &m.secrets {
            check(
                obs.secrets_present.contains(&s.name),
                format!("secret {} set", s.name),
            );
        }

        // Inside a container the host source isn't visible; check that the
        // container path is there (i.e. the compose override was applied).
        let in_container = running_in_container();
        for p in &m.paths {
            match lock.mounts.get(&p.container_path) {
                Some(host) if in_container => check(
                    Path::new(&p.container_path).is_dir(),
                    format!(
                        "{} mounted in this container (source {host}; apply compose.override.yml)",
                        p.container_path
                    ),
                ),
                Some(host) => check(
                    Path::new(host).is_dir(),
                    format!("{} → {host} exists", p.container_path),
                ),
                None => check(false, format!("{} not mapped", p.container_path)),
            }
        }

        for s in &m.mcp_servers {
            let url = match s.locality {
                Locality::Anywhere => s.base_url.clone(),
                Locality::Node => lock.server_endpoints.get(&s.id).cloned(),
                Locality::Central => None,
            };
            match url {
                Some(url) => {
                    let reachable = self
                        .http
                        .get(&url)
                        .timeout(std::time::Duration::from_secs(10))
                        .send()
                        .await
                        .is_ok();
                    check(reachable, format!("server {} reachable at {url}", s.id));
                }
                None if s.locality == Locality::Central => check(
                    true,
                    format!(
                        "server {} is central (checked via the druids gateway in phase 3c)",
                        s.id
                    ),
                ),
                None => check(false, format!("server {} has no endpoint", s.id)),
            }
        }
        Ok(checks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        manifest::*,
        plan::{Class, Observation},
        state::temp_state,
    };

    fn manifest(with_mount: bool) -> RealmManifest {
        RealmManifest {
            schema_version: MANIFEST_SCHEMA,
            realm: "r".into(),
            source: String::new(),
            permission_rules_version: 1,
            min_agentrealm_version: None,
            policy: PolicySettings::default(),
            mcp_servers: vec![],
            models: vec![],
            secrets: vec![SecretRequirement {
                name: "AGENTREALM_TEST_TOKEN_XYZ".into(),
                description: "test".into(),
                used_by: vec![],
            }],
            paths: if with_mount {
                vec![PathRequirement {
                    container_path: "/app/data".into(),
                    used_by: vec![],
                }]
            } else {
                vec![]
            },
            problems: vec![],
            warnings: vec![],
        }
    }

    fn obs() -> Observation {
        Observation {
            ollama_models: Ok(HashSet::new()),
            secrets_present: HashSet::new(),
            agentrealm_version: "0.1.0".into(),
            supported_rules: vec![1],
            missing_mount_sources: HashSet::new(),
        }
    }

    #[tokio::test]
    async fn apply_requires_answers_then_records_and_reconciles_removals() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(true);
        let plan1 = p.plan(&m).await.unwrap().0;
        let mut quiet = |_: String| {};

        let err = p
            .apply(&m, &plan1, &Answers::default(), &mut quiet)
            .await
            .unwrap_err();
        assert!(matches!(err, ProvisionError::MissingInput(ref v) if v.len() == 2));

        let mut answers = Answers::default();
        answers
            .secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "s3cret".into());
        answers
            .mounts
            .insert("/app/data".into(), dir.to_string_lossy().into());
        let lock = p.apply(&m, &plan1, &answers, &mut quiet).await.unwrap();
        assert_eq!(lock.manifest_hash, m.content_hash());
        assert_eq!(
            p.state()
                .load_secrets()
                .unwrap()
                .get("AGENTREALM_TEST_TOKEN_XYZ")
                .map(String::as_str),
            Some("s3cret")
        );
        let compose = std::fs::read_to_string(dir.join("compose.override.yml")).unwrap();
        assert!(compose.contains("      - type: bind\n"), "{compose}");
        assert!(
            compose.contains(&format!("source: \"{}\"", dir.display())),
            "{compose}"
        );
        assert!(compose.contains("target: \"/app/data\""), "{compose}");

        // The deployment drops the mount: upgrade plans a removal and applies it.
        let m2 = manifest(false);
        let mut o = obs();
        o.secrets_present.insert("AGENTREALM_TEST_TOKEN_XYZ".into());
        let plan2 = p.plan(&m2).await.unwrap().0;
        assert!(plan2.drifted());
        assert!(plan2.has(Class::Removal));
        let lock2 = p
            .apply(&m2, &plan2, &Answers::default(), &mut quiet)
            .await
            .unwrap();
        assert!(lock2.mounts.is_empty());
        assert!(p.plan(&m2).await.unwrap().0.is_satisfied());

        let checks = p.verify(&m2, &lock2).await.unwrap();
        assert!(
            checks
                .iter()
                .any(|c| c.ok && c.summary.starts_with("rules self-test"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn blocking_plans_are_refused() {
        let state = temp_state();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let mut m = manifest(false);
        m.permission_rules_version = 99;
        let plan = p.plan(&m).await.unwrap().0;
        let err = p
            .apply(&m, &plan, &Answers::default(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ProvisionError::Blocked(_)));
    }

    fn with_realm(mut m: RealmManifest, realm: &str) -> RealmManifest {
        m.realm = realm.into();
        m
    }

    #[tokio::test]
    async fn a_secret_still_required_by_another_realm_is_kept() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let mut answers = Answers::default();
        answers
            .secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "shared".into());
        let mut quiet = |_: String| {};
        // Two realms both require the same secret.
        for realm in ["a", "b"] {
            let m = with_realm(manifest(false), realm);
            let plan = p.plan(&m).await.unwrap().0;
            p.apply(&m, &plan, &answers, &mut quiet).await.unwrap();
        }
        // Realm `a` stops requiring it.
        let mut m = with_realm(manifest(false), "a");
        m.secrets.clear();
        let plan = p.plan(&m).await.unwrap().0;
        assert!(plan.has(Class::Removal));
        let lock = p
            .apply(&m, &plan, &Answers::default(), &mut quiet)
            .await
            .unwrap();
        assert!(lock.secrets.is_empty(), "realm `a` no longer references it");
        assert_eq!(
            p.state()
                .load_secrets()
                .unwrap()
                .get("AGENTREALM_TEST_TOKEN_XYZ")
                .map(String::as_str),
            Some("shared"),
            "the value stays while realm `b` requires it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn conflicting_mounts_are_refused_before_changes() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let mut quiet = |_: String| {};
        let srv_a = dir.join("srv-a").to_string_lossy().to_string();
        let srv_b = dir.join("srv-b").to_string_lossy().to_string();
        let answer = |host: &str| {
            let mut a = Answers::default();
            a.secrets
                .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "t".into());
            a.mounts.insert("/app/data".into(), host.into());
            a
        };
        let ma = with_realm(manifest(true), "a");
        p.apply(
            &ma,
            &p.plan(&ma).await.unwrap().0,
            &answer(&srv_a),
            &mut quiet,
        )
        .await
        .unwrap();
        let mb = with_realm(manifest(true), "b");
        let err = p
            .apply(
                &mb,
                &p.plan(&mb).await.unwrap().0,
                &answer(&srv_b),
                &mut quiet,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, ProvisionError::Conflict(ref m) if m.contains(&srv_a)),
            "{err}"
        );
        assert!(
            p.state().load_lock("b").unwrap().is_none(),
            "nothing applied"
        );
        // The same source is fine.
        p.apply(
            &mb,
            &p.plan(&mb).await.unwrap().0,
            &answer(&srv_a),
            &mut quiet,
        )
        .await
        .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn blank_answers_are_unanswered_and_refused_before_changes() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(false);
        let plan = p.plan(&m).await.unwrap().0;
        let mut answers = Answers::default();
        answers
            .secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "   ".into());
        let err = p.apply(&m, &plan, &answers, &mut |_| {}).await.unwrap_err();
        assert!(matches!(err, ProvisionError::MissingInput(_)), "{err}");
        assert!(p.state().load_lock("r").unwrap().is_none());
        assert!(Answers::default().normalized().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn multiline_secret_answers_are_rejected() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(false);
        let mut answers = Answers::default();
        answers
            .secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "a\nEVIL=1".into());
        let err = p
            .apply(&m, &p.plan(&m).await.unwrap().0, &answers, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ProvisionError::Answers(_)), "{err}");
        assert!(!p.state().secrets_path().exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nested_or_equal_mounts_must_share_a_host_subtree() {
        // Same path: same source only.
        assert!(!mounts_conflict(
            "/app/data",
            "/srv/a",
            "/app/data",
            "/srv/a/"
        ));
        assert!(mounts_conflict(
            "/app/data",
            "/srv/a",
            "/app/data",
            "/srv/b"
        ));
        // Nested: the child must be the matching subdirectory of the parent's source.
        assert!(mounts_conflict(
            "/app/data",
            "/srv/a",
            "/app/data/reports",
            "/srv/b"
        ));
        assert!(mounts_conflict(
            "/app/data/reports",
            "/srv/b",
            "/app/data",
            "/srv/a"
        ));
        assert!(!mounts_conflict(
            "/app/data",
            "/srv/a",
            "/app/data/reports",
            "/srv/a/reports"
        ));
        // Siblings and prefix look-alikes don't overlap.
        assert!(!mounts_conflict(
            "/app/data",
            "/srv/a",
            "/app/database",
            "/srv/b"
        ));
        assert!(!mounts_conflict("/app/a", "/srv/a", "/app/b", "/srv/b"));
    }

    #[test]
    fn compose_override_escapes_awkward_host_paths() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let mut lock = Lock {
            realm: "r".into(),
            ..Default::default()
        };
        lock.mounts
            .insert("/app/data".into(), "/srv/a \"q\":c$HOME\\x".into());
        p.state().save_lock(&lock).unwrap();
        p.write_compose_override().unwrap();
        let yaml = std::fs::read_to_string(dir.join("compose.override.yml")).unwrap();
        assert!(
            yaml.contains(r#"source: "/srv/a \"q\":c$$HOME\\x""#),
            "quotes and backslashes escaped, $ doubled, ':' harmless in long form:\n{yaml}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_plan_that_went_stale_is_refused() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(false);
        let stale = p.plan(&m).await.unwrap().0;
        // Another reconciliation provides the secret in the meantime.
        let mut up = BTreeMap::new();
        up.insert("AGENTREALM_TEST_TOKEN_XYZ".to_owned(), Some("x".to_owned()));
        p.state().update_secrets(&up).unwrap();
        let mut answers = Answers::default();
        answers
            .secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "y".into());
        let err = p
            .apply(&m, &stale, &answers, &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ProvisionError::PlanChanged), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ollama_requests_carry_the_provisioned_key_but_other_requests_do_not() {
        if std::env::var_os("OLLAMA_API_KEY").is_some() {
            return; // the environment would take precedence over the file
        }
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let auth = |req: reqwest::RequestBuilder| {
            req.build()
                .unwrap()
                .headers()
                .get("authorization")
                .map(|v| v.to_str().unwrap().to_owned())
        };
        assert_eq!(
            auth(p.ollama(p.http.get("http://127.0.0.1:1/api/tags"))),
            None
        );
        let mut up = BTreeMap::new();
        up.insert("OLLAMA_API_KEY".to_owned(), Some("k1".to_owned()));
        p.state().update_secrets(&up).unwrap();
        assert_eq!(
            auth(p.ollama(p.http.get("http://127.0.0.1:1/api/tags"))).as_deref(),
            Some("Bearer k1")
        );
        assert_eq!(
            auth(p.http.get("https://mcp.example.com/")),
            None,
            "MCP probes unaffected"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_wrong_mount_path_is_asked_again_and_new_paths_are_created() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(true);
        let mut quiet = |_: String| {};
        // First install with a typo'd path: it's created, so it exists.
        let typo = dir.join("typo");
        let mut a = Answers::default();
        a.secrets
            .insert("AGENTREALM_TEST_TOKEN_XYZ".into(), "t".into());
        a.mounts
            .insert("/app/data".into(), typo.to_string_lossy().into());
        let plan = p.plan(&m).await.unwrap().0;
        p.apply(&m, &plan, &a, &mut quiet).await.unwrap();
        assert!(typo.is_dir(), "missing host directories are created");

        // The source disappears: the mount needs input again, defaulting to the record.
        std::fs::remove_dir_all(&typo).unwrap();
        let (plan, lock) = p.plan(&m).await.unwrap();
        assert!(
            plan.of(Class::NeedsInput)
                .any(|i| matches!(i.action, Action::MapMount { .. }))
        );
        let d = p.defaults(&m, lock.as_ref());
        assert_eq!(d.mounts["/app/data"], typo.to_string_lossy());

        // Correcting it with an answer applies and creates the new path.
        let fixed = dir.join("fixed");
        let mut a = Answers::default();
        a.mounts
            .insert("/app/data".into(), fixed.to_string_lossy().into());
        let lock = p.apply(&m, &plan, &a, &mut quiet).await.unwrap();
        assert_eq!(lock.mounts["/app/data"], fixed.to_string_lossy());
        assert!(fixed.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_default_mount_lives_under_the_state_dir() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let d = p.defaults(&manifest(true), None);
        if !running_in_container() {
            assert_eq!(
                d.mounts["/app/data"],
                dir.join("realms/r/mounts/app/data").to_string_lossy()
            );
        }
    }

    #[test]
    fn answers_file_parses() {
        let a: Answers = toml::from_str(
            "[secrets]\nGITHUB_TOKEN = \"x\"\n[mounts]\n\"/app/data\" = \"/srv/d\"\n[endpoints]\nfiles = \"http://h/mcp\"\n",
        )
        .unwrap();
        assert_eq!(a.mounts["/app/data"], "/srv/d");
        assert_eq!(a.endpoints["files"], "http://h/mcp");
    }
}
