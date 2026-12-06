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
        toml::from_str(&text).map_err(|e| ProvisionError::Answers(e.to_string()))
    }

    fn answers(&self, action: &Action) -> bool {
        match action {
            Action::ProvideSecret { name, .. } => self.secrets.contains_key(name),
            Action::MapMount { container_path } => self.mounts.contains_key(container_path),
            Action::ProvideEndpoint { server } => self.endpoints.contains_key(server),
            _ => true,
        }
    }

    /// Ask the operator for every needed input not already answered. Secrets
    /// are read without echo.
    pub fn gather_interactively(&mut self, plan: &Plan) -> Result<()> {
        let stdin = std::io::stdin();
        let line = |prompt: &str| -> Result<String> {
            print!("{prompt}");
            std::io::stdout().flush()?;
            let mut s = String::new();
            stdin.lock().read_line(&mut s)?;
            Ok(s.trim().to_owned())
        };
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
                    let v = line(&format!("  host path for {container_path}: "))?;
                    if !v.is_empty() {
                        self.mounts.insert(container_path.clone(), v);
                    }
                }
                Action::ProvideEndpoint { server } => {
                    let v = line(&format!("  endpoint URL of node-local server {server}: "))?;
                    if !v.is_empty() {
                        self.endpoints.insert(server.clone(), v);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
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

    async fn ollama_models(&self) -> std::result::Result<HashSet<String>, String> {
        let resp = self
            .http
            .get(format!("{}/api/tags", self.ollama_url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("{}: {e}", self.ollama_url))?;
        let tags: Tags = resp.json().await.map_err(|e| e.to_string())?;
        Ok(tags.models.into_iter().map(|m| m.name).collect())
    }

    pub async fn observe(&self, m: &RealmManifest) -> Result<Observation> {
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
        })
    }

    pub async fn plan(&self, m: &RealmManifest) -> Result<(Plan, Option<Lock>)> {
        let lock = self.state.load_lock(&m.realm)?;
        let obs = self.observe(m).await?;
        Ok((plan::plan(m, lock.as_ref(), &obs), lock))
    }

    async fn pull(&self, model: &str, progress: &mut dyn FnMut(String)) -> Result<()> {
        let mut resp = self
            .http
            .post(format!("{}/api/pull", self.ollama_url))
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
        previous: Option<&Lock>,
        answers: &Answers,
        progress: &mut dyn FnMut(String),
    ) -> Result<Lock> {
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
        let mut lock = previous.cloned().unwrap_or_default();
        for item in plan.of(Class::Removal) {
            match &item.action {
                Action::RemoveSecret { name } => {
                    secret_updates.insert(name.clone(), None);
                    lock.secrets.remove(name);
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
            yaml.push_str("    volumes:\n");
            for (container, host) in &mounts {
                yaml.push_str(&format!("      - \"{host}:{container}\"\n"));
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

        for p in &m.paths {
            match lock.mounts.get(&p.container_path) {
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
            warnings: vec![],
        }
    }

    fn obs() -> Observation {
        Observation {
            ollama_models: Ok(HashSet::new()),
            secrets_present: HashSet::new(),
            agentrealm_version: "0.1.0".into(),
            supported_rules: vec![1],
        }
    }

    #[tokio::test]
    async fn apply_requires_answers_then_records_and_reconciles_removals() {
        let state = temp_state();
        let dir = state.dir().to_path_buf();
        let p = Provisioner::new(state, "http://127.0.0.1:1").unwrap();
        let m = manifest(true);
        let plan1 = plan::plan(&m, None, &obs());
        let mut quiet = |_: String| {};

        let err = p
            .apply(&m, &plan1, None, &Answers::default(), &mut quiet)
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
        let lock = p
            .apply(&m, &plan1, None, &answers, &mut quiet)
            .await
            .unwrap();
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
        assert!(compose.contains(&format!("\"{}:/app/data\"", dir.display())));

        // The deployment drops the mount: upgrade plans a removal and applies it.
        let m2 = manifest(false);
        let mut o = obs();
        o.secrets_present.insert("AGENTREALM_TEST_TOKEN_XYZ".into());
        let plan2 = plan::plan(&m2, Some(&lock), &o);
        assert!(plan2.drifted());
        assert!(plan2.has(Class::Removal));
        let lock2 = p
            .apply(&m2, &plan2, Some(&lock), &Answers::default(), &mut quiet)
            .await
            .unwrap();
        assert!(lock2.mounts.is_empty());
        assert!(plan::plan(&m2, Some(&lock2), &o).is_satisfied());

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
        let plan = plan::plan(&m, None, &obs());
        let err = p
            .apply(&m, &plan, None, &Answers::default(), &mut |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ProvisionError::Blocked(_)));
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
