//! What this node has applied: per-realm lock files and the secrets file,
//! under the node state directory.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{ProvisionError, Result};

/// Held while a process reconciles; released on drop.
pub struct NodeLock {
    _file: std::fs::File,
}

/// Secret names are environment-variable names; values are single lines
/// (the secrets file is line-based).
pub fn validate_secret(name: &str, value: &str) -> Result<()> {
    let valid_name = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid_name {
        return Err(ProvisionError::Answers(format!(
            "invalid secret name `{name}` (use letters, digits and '_')"
        )));
    }
    if value.contains(['\n', '\r']) {
        return Err(ProvisionError::Answers(format!(
            "secret `{name}` contains a line break; secrets must be single-line"
        )));
    }
    Ok(())
}

/// What `install`/`upgrade` applied for one realm. `upgrade` plans against it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lock {
    pub realm: String,
    pub manifest_hash: String,
    pub schema_version: u32,
    pub permission_rules_version: u32,
    /// Unix seconds.
    pub applied_at: u64,
    /// `provider/model` keys present when applied.
    pub models: BTreeSet<String>,
    /// Secret *names* provided (values live only in the secrets file).
    pub secrets: BTreeSet<String>,
    /// Container path → host path.
    pub mounts: BTreeMap<String, String>,
    /// Node-local MCP server id → endpoint the operator runs.
    pub server_endpoints: BTreeMap<String, String>,
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The node state directory.
pub struct NodeState {
    dir: PathBuf,
}

impl NodeState {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn lock_path(&self, realm: &str) -> PathBuf {
        self.dir.join("realms").join(realm).join("lock.json")
    }

    /// Exclusive, node-wide lock for reconciliation: serializes concurrent
    /// `install`/`upgrade` runs across processes (secrets read-merge-write,
    /// lock files, compose override). Blocks until available.
    pub fn lock_node(&self) -> Result<NodeLock> {
        std::fs::create_dir_all(&self.dir)?;
        restrict(&self.dir, 0o700)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(".reconcile.lock"))?;
        file.lock()?;
        Ok(NodeLock { _file: file })
    }

    pub fn secrets_path(&self) -> PathBuf {
        self.dir.join("secrets.env")
    }

    pub fn load_lock(&self, realm: &str) -> Result<Option<Lock>> {
        match std::fs::read_to_string(self.lock_path(realm)) {
            Ok(t) => Ok(Some(serde_json::from_str(&t)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save_lock(&self, lock: &Lock) -> Result<()> {
        let path = self.lock_path(&lock.realm);
        write_private(&path, &serde_json::to_vec_pretty(lock)?)
    }

    /// All realms with a lock file.
    pub fn locked_realms(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.dir.join("realms")) else {
            return Vec::new();
        };
        let mut out: Vec<String> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("lock.json").is_file())
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        out.sort();
        out
    }

    /// Provisioned secrets (`NAME=value` lines).
    pub fn load_secrets(&self) -> Result<HashMap<String, String>> {
        let text = match std::fs::read_to_string(self.secrets_path()) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(e) => return Err(e.into()),
        };
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_owned(), v.to_owned()))
            .collect())
    }

    /// Merge `updates` into the secrets file; `None` values remove a secret.
    pub fn update_secrets(&self, updates: &BTreeMap<String, Option<String>>) -> Result<()> {
        for (k, v) in updates {
            validate_secret(k, v.as_deref().unwrap_or(""))?;
        }
        if updates.is_empty() {
            return Ok(());
        }
        let mut all: BTreeMap<String, String> = self.load_secrets()?.into_iter().collect();
        for (k, v) in updates {
            match v {
                Some(v) => {
                    all.insert(k.clone(), v.clone());
                }
                None => {
                    all.remove(k);
                }
            }
        }
        let mut text = String::from(
            "# agentrealm provisioned secrets. Managed by `agentrealm install/upgrade`.\n",
        );
        for (k, v) in &all {
            text.push_str(&format!("{k}={v}\n"));
        }
        write_private(&self.secrets_path(), text.as_bytes())
    }
}

/// Write via a temp file, with 0700 directories and a 0600 file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        restrict(dir, 0o700)?;
    }
    // Unique per process: concurrent writers never share a temp file.
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    restrict(&tmp, 0o600)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) fn temp_state() -> NodeState {
    let dir = std::env::temp_dir().join(format!(
        "agentrealm-state-{}-{}",
        std::process::id(),
        uuid_like()
    ));
    NodeState::new(dir)
}

#[cfg(test)]
fn uuid_like() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    (now() as u128) << 32 | N.fetch_add(1, Ordering::Relaxed) as u128
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_and_secrets_roundtrip_privately() {
        let state = temp_state();
        assert!(state.load_lock("r").unwrap().is_none());
        let lock = Lock {
            realm: "r".into(),
            manifest_hash: "sha256:x".into(),
            ..Default::default()
        };
        state.save_lock(&lock).unwrap();
        assert_eq!(state.load_lock("r").unwrap(), Some(lock));
        assert_eq!(state.locked_realms(), ["r"]);

        let mut up = BTreeMap::new();
        up.insert("A".to_owned(), Some("1=2".to_owned()));
        up.insert("B".to_owned(), Some("x".to_owned()));
        state.update_secrets(&up).unwrap();
        let mut rm = BTreeMap::new();
        rm.insert("B".to_owned(), None);
        state.update_secrets(&rm).unwrap();
        let secrets = state.load_secrets().unwrap();
        assert_eq!(
            secrets.get("A").map(String::as_str),
            Some("1=2"),
            "values may contain '='"
        );
        assert!(!secrets.contains_key("B"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(state.secrets_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(state.dir());
    }

    #[test]
    fn secrets_must_be_single_line_env_names() {
        let state = temp_state();
        for (name, value) in [
            ("A", "line1\nline2"),
            ("A", "x\r"),
            ("1A", "x"),
            ("A-B", "x"),
            ("", "x"),
        ] {
            let mut up = BTreeMap::new();
            up.insert(name.to_owned(), Some(value.to_owned()));
            assert!(
                state.update_secrets(&up).is_err(),
                "{name:?}={value:?} should be rejected"
            );
        }
        assert!(
            !state.secrets_path().exists(),
            "nothing written on rejection"
        );
        let _ = std::fs::remove_dir_all(state.dir());
    }

    #[test]
    fn node_lock_is_exclusive() {
        let state = temp_state();
        let guard = state.lock_node().unwrap();
        let path = state.dir().join(".reconcile.lock");
        let other = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(other.try_lock().is_err(), "a second holder must wait");
        drop(guard);
        assert!(other.try_lock().is_ok(), "released on drop");
        let _ = std::fs::remove_dir_all(state.dir());
    }
}
