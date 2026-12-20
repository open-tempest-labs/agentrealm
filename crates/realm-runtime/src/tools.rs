//! Native realm tools (DESIGN §8.1): `read_file`, `write_file`, `list_files`
//! and `fetch_url`, with agentdruids' parameter names.
//!
//! Every call is checked with the shared permission rules (`realm-policy`,
//! docs/permissions.md): the Elemental's `resourceAccess` ∩ the assumed
//! druid's. File tools also resolve paths only inside the node's provisioned
//! mounts and re-check the **real** path (symlinks followed) before touching
//! the filesystem. Writes and URL fetches need approval (`Approver`); reads
//! don't.

use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::{operation::Emitter, tool::ToolProvider};
use realm_policy::{Decision, check_location, normalize_location};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, JsonObject, Tool,
};
use serde_json::{Value, json};

/// Cap on file and HTTP bodies returned to the model.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

/// A tool call that needs the user's go-ahead.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool_call_id: String,
    pub tool: String,
    /// One line describing the effect, e.g. "write 120 bytes to file:///…".
    pub summary: String,
    pub input: Value,
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn approve(&self, request: &ApprovalRequest) -> bool;
}

/// Denies everything that needs approval (no one to ask).
pub struct DenyAll;

#[async_trait]
impl Approver for DenyAll {
    async fn approve(&self, _: &ApprovalRequest) -> bool {
        false
    }
}

/// Approves everything (explicit opt-in, e.g. `run --approve`).
pub struct AllowAll;

#[async_trait]
impl Approver for AllowAll {
    async fn approve(&self, _: &ApprovalRequest) -> bool {
        true
    }
}

/// Where `file:///` paths live on this node (DESIGN §8.4).
#[derive(Debug, Clone, Default)]
pub struct FileAccess {
    /// Provisioned mounts: container path → host source (from install locks).
    pub mounts: BTreeMap<String, String>,
    /// Inside the container the container path *is* the physical path.
    pub in_container: bool,
}

impl FileAccess {
    pub fn detect_container() -> bool {
        std::env::var("AGENTREALM_IN_CONTAINER").is_ok_and(|v| v == "1")
            || Path::new("/.dockerenv").exists()
    }
}

/// The native tools for one Elemental turn.
pub struct RealmTools {
    elemental_grants: Vec<String>,
    /// The assumed druid's grants; `None` when no druid is embodied.
    druid_grants: Option<Vec<String>>,
    files: Arc<FileAccess>,
    approver: Arc<dyn Approver>,
    http: reqwest::Client,
}

fn text(s: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(s)])
}

fn refuse(s: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(s)])
}

fn schema(props: Value, required: &[&str]) -> Arc<JsonObject> {
    let v = json!({ "type": "object", "properties": props, "required": required });
    Arc::new(v.as_object().cloned().unwrap_or_default())
}

fn arg<'a>(call: &'a CallToolRequestParams, name: &str) -> Option<&'a str> {
    call.arguments.as_ref()?.get(name)?.as_str()
}

/// Lexical join that never climbs above `base` (inputs are already
/// normalized, so `..` can't appear; this is belt and braces).
fn join_inside(base: &Path, rest: &Path) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for c in rest.components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

/// The canonical path of `p`, or of its nearest existing ancestor with the
/// remaining components appended (for files that don't exist yet).
fn canonical_or_parent(p: &Path) -> std::io::Result<PathBuf> {
    if let Ok(c) = p.canonicalize() {
        return Ok(c);
    }
    let mut missing = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        match cur.canonicalize() {
            Ok(base) => {
                let mut out = base;
                for m in missing.iter().rev() {
                    out.push(m);
                }
                return Ok(out);
            }
            Err(e) => {
                let name = cur.file_name().map(|n| n.to_owned()).ok_or(e)?;
                missing.push(name);
                if !cur.pop() {
                    return Err(std::io::Error::other("no existing ancestor"));
                }
            }
        }
    }
}

impl RealmTools {
    pub fn new(
        elemental_grants: Vec<String>,
        druid_grants: Option<Vec<String>>,
        files: Arc<FileAccess>,
        approver: Arc<dyn Approver>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .unwrap_or_default();
        Self {
            elemental_grants,
            druid_grants,
            files,
            approver,
            http,
        }
    }

    fn policy(&self, location: &str) -> Result<String, String> {
        match check_location(
            &self.elemental_grants,
            self.druid_grants.as_deref(),
            location,
        ) {
            Decision::Allow { .. } => {
                normalize_location(location).map_err(|d| format!("denied: {d}"))
            }
            Decision::Deny(d) => Err(format!("denied: {d} for {location}")),
        }
    }

    fn has_scheme(&self, schemes: &[&str]) -> bool {
        self.elemental_grants
            .iter()
            .any(|g| schemes.iter().any(|s| g.starts_with(s)))
    }

    /// Policy, then mount resolution, then real-path confinement and a
    /// re-check of the policy against the real path.
    fn resolve_file(&self, file_url: &str, dir: bool) -> Result<(PathBuf, String), String> {
        // A directory is checked as `…/`: a `base/**` grant covers what's
        // under the directory, which is exactly what listing it reveals.
        let as_dir = |u: &str| {
            if dir && !u.ends_with('/') {
                format!("{u}/")
            } else {
                u.to_owned()
            }
        };
        let normalized = self.policy(&as_dir(file_url))?;
        let container = url::Url::parse(&normalized)
            .ok()
            .and_then(|u| u.to_file_path().ok())
            .ok_or_else(|| format!("invalid file URL {file_url}"))?;
        let container_str = container.to_string_lossy().to_string();

        let (root, host) = self
            .files
            .mounts
            .iter()
            .filter(|(c, _)| {
                container_str == **c
                    || container_str.starts_with(&format!("{}/", c.trim_end_matches('/')))
            })
            .max_by_key(|(c, _)| c.len())
            .ok_or_else(|| {
                format!(
                    "{normalized} is not on a provisioned mount on this node (agentrealm install)"
                )
            })?;
        let rest = container
            .strip_prefix(root)
            .map_err(|_| "path outside its mount".to_owned())?;
        let physical_root = if self.files.in_container {
            PathBuf::from(root)
        } else {
            PathBuf::from(host)
        };
        let physical = join_inside(&physical_root, rest).ok_or("path escapes its mount")?;

        // Real-path confinement (symlinks followed), then re-check the policy
        // against the container path the real location corresponds to.
        let real_root = physical_root
            .canonicalize()
            .map_err(|e| format!("mount {root} unavailable: {e}"))?;
        let real = canonical_or_parent(&physical).map_err(|e| format!("{normalized}: {e}"))?;
        let inside = real
            .strip_prefix(&real_root)
            .map_err(|_| format!("denied: {normalized} resolves outside its mount"))?;
        let real_container =
            join_inside(Path::new(root), inside).ok_or("path escapes its mount")?;
        let real_url = url::Url::from_file_path(&real_container)
            .map_err(|_| "invalid resolved path".to_owned())?;
        self.policy(&as_dir(real_url.as_str()))
            .map_err(|e| format!("{e} (resolved from {normalized})"))?;
        let display = if dir {
            normalized.trim_end_matches('/').to_owned()
        } else {
            normalized
        };
        Ok((real, display))
    }

    async fn approve(&self, id: &str, tool: &str, summary: String, input: Value) -> bool {
        self.approver
            .approve(&ApprovalRequest {
                tool_call_id: id.to_owned(),
                tool: tool.to_owned(),
                summary,
                input,
            })
            .await
    }

    async fn read_file(&self, call: &CallToolRequestParams) -> CallToolResult {
        let Some(url) = arg(call, "file_url") else {
            return refuse("file_url is required");
        };
        let (path, url) = match self.resolve_file(url, false) {
            Ok(r) => r,
            Err(e) => return refuse(e),
        };
        match tokio::fs::read(&path).await {
            Ok(bytes) => {
                let truncated = bytes.len() > MAX_BYTES;
                let mut s =
                    String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]).to_string();
                if truncated {
                    s.push_str(&format!("\n…[truncated at {MAX_BYTES} bytes]"));
                }
                text(s)
            }
            Err(e) => refuse(format!("{url}: {e}")),
        }
    }

    async fn list_files(&self, call: &CallToolRequestParams) -> CallToolResult {
        let Some(url) = arg(call, "directory_url") else {
            return refuse("directory_url is required");
        };
        let (path, url) = match self.resolve_file(url, true) {
            Ok(r) => r,
            Err(e) => return refuse(e),
        };
        let mut dir = match tokio::fs::read_dir(&path).await {
            Ok(d) => d,
            Err(e) => return refuse(format!("{url}: {e}")),
        };
        let mut entries = Vec::new();
        while let Ok(Some(entry)) = dir.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            let meta = entry.metadata().await.ok();
            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
            let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            entries.push(json!({
                "name": name,
                "url": format!("{}/{}{}", url.trim_end_matches('/'), name, if is_dir { "/" } else { "" }),
                "type": if is_dir { "directory" } else { "file" },
                "size": size,
            }));
        }
        entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        text(serde_json::to_string_pretty(&entries).unwrap_or_default())
    }

    async fn write_file(&self, id: &str, call: &CallToolRequestParams) -> CallToolResult {
        let (Some(url), Some(content)) = (arg(call, "file_url"), arg(call, "content")) else {
            return refuse("file_url and content are required");
        };
        let (path, url) = match self.resolve_file(url, false) {
            Ok(r) => r,
            Err(e) => return refuse(e),
        };
        let summary = format!("write {} bytes to {url}", content.len());
        let input = json!({ "file_url": url, "bytes": content.len() });
        if !self.approve(id, "write_file", summary, input).await {
            return refuse(format!("the user did not approve writing {url}"));
        }
        if let Some(parent) = path.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            return refuse(format!("{url}: {e}"));
        }
        match tokio::fs::write(&path, content).await {
            Ok(()) => text(format!("wrote {} bytes to {url}", content.len())),
            Err(e) => refuse(format!("{url}: {e}")),
        }
    }

    async fn fetch_url(&self, id: &str, call: &CallToolRequestParams) -> CallToolResult {
        let Some(url) = arg(call, "url") else {
            return refuse("url is required");
        };
        let mut current = match self.policy(url) {
            Ok(u) => u,
            Err(e) => return refuse(e),
        };
        if !current.starts_with("http") {
            return refuse("fetch_url takes http(s) URLs");
        }
        let summary = format!("fetch {current}");
        if !self
            .approve(id, "fetch_url", summary, json!({ "url": current }))
            .await
        {
            return refuse(format!("the user did not approve fetching {current}"));
        }
        // Follow redirects manually so every hop is checked by the policy.
        for _ in 0..=MAX_REDIRECTS {
            let resp = match self.http.get(&current).send().await {
                Ok(r) => r,
                Err(e) => return refuse(format!("{current}: {e}")),
            };
            if resp.status().is_redirection() {
                let next = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|loc| url::Url::parse(&current).ok()?.join(loc).ok());
                let Some(next) = next else {
                    return refuse(format!("{current}: redirect without a usable Location"));
                };
                current = match self.policy(next.as_str()) {
                    Ok(u) => u,
                    Err(e) => return refuse(format!("redirect refused: {e}")),
                };
                continue;
            }
            let status = resp.status();
            let bytes = match resp.bytes().await {
                Ok(b) => b,
                Err(e) => return refuse(format!("{current}: {e}")),
            };
            let body = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_BYTES)]).to_string();
            return if status.is_success() {
                text(body)
            } else {
                refuse(format!("{current}: HTTP {status}\n{body}"))
            };
        }
        refuse(format!("too many redirects from {url}"))
    }
}

#[async_trait]
impl<S: Send + Sync + 'static> ToolProvider<S> for RealmTools {
    async fn tools(&self, _: &S) -> Result<Vec<Tool>> {
        let mut tools = Vec::new();
        if self.has_scheme(&["file://"]) {
            tools.push(Tool::new(
                "read_file",
                "Read a text file. Takes a file:/// URL the Elemental is granted; use exact paths from list_files.",
                schema(json!({ "file_url": { "type": "string", "description": "file:/// URL to read" } }), &["file_url"]),
            ));
            tools.push(Tool::new(
                "list_files",
                "List a directory. Takes a file:/// URL the Elemental is granted.",
                schema(json!({ "directory_url": { "type": "string", "description": "file:/// URL of a directory" } }), &["directory_url"]),
            ));
            tools.push(Tool::new(
                "write_file",
                "Write a text file (creates or replaces it). Takes a granted file:/// URL; the user is asked to approve.",
                schema(
                    json!({
                        "file_url": { "type": "string", "description": "file:/// URL to write" },
                        "content": { "type": "string", "description": "the full file content" }
                    }),
                    &["file_url", "content"],
                ),
            ));
        }
        if self.has_scheme(&["http://", "https://"]) {
            tools.push(Tool::new(
                "fetch_url",
                "Fetch an http(s) URL the Elemental is granted; the user is asked to approve.",
                schema(
                    json!({ "url": { "type": "string", "description": "http(s) URL" } }),
                    &["url"],
                ),
            ));
        }
        Ok(tools)
    }

    async fn call(
        &self,
        _: &S,
        request_id: &str,
        call: CallToolRequestParams,
        _: &Emitter,
    ) -> Result<CallToolResult, ErrorData> {
        Ok(match call.name.as_ref() {
            "read_file" => self.read_file(&call).await,
            "list_files" => self.list_files(&call).await,
            "write_file" => self.write_file(request_id, &call).await,
            "fetch_url" => self.fetch_url(request_id, &call).await,
            other => refuse(format!("unknown tool {other}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Counting(AtomicUsize, bool);

    #[async_trait]
    impl Approver for Counting {
        async fn approve(&self, _: &ApprovalRequest) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1
        }
    }

    fn call(name: &str, args: Value) -> CallToolRequestParams {
        let mut c = CallToolRequestParams::new(name.to_owned());
        c.arguments = args.as_object().cloned();
        c
    }

    fn body(r: &CallToolResult) -> String {
        r.content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    /// A host directory mounted at /app/data, with grants on it.
    fn setup(approve: bool, druid: Option<Vec<String>>) -> (RealmTools, PathBuf, Arc<Counting>) {
        // Unique per test: clock resolution alone can collide across
        // parallel tests.
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let host = std::env::temp_dir().join(format!(
            "agentrealm-tools-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(host.join("sub")).unwrap();
        std::fs::write(host.join("a.txt"), "hello").unwrap();
        let mut mounts = BTreeMap::new();
        mounts.insert("/app/data".to_owned(), host.to_string_lossy().to_string());
        let approver = Arc::new(Counting(AtomicUsize::new(0), approve));
        let tools = RealmTools::new(
            vec!["file:///app/data/**/*".into()],
            druid,
            Arc::new(FileAccess {
                mounts,
                in_container: false,
            }),
            approver.clone(),
        );
        (tools, host, approver)
    }

    fn any_druid() -> Option<Vec<String>> {
        Some(vec!["file:///**".into(), "https://**".into()])
    }

    #[tokio::test]
    async fn reads_and_lists_inside_the_mount_without_approval() {
        let (t, host, approver) = setup(false, any_druid());
        let r = t
            .read_file(&call(
                "read_file",
                json!({"file_url": "file:///app/data/a.txt"}),
            ))
            .await;
        assert_eq!(body(&r), "hello");
        let r = t
            .list_files(&call(
                "list_files",
                json!({"directory_url": "file:///app/data/"}),
            ))
            .await;
        assert!(
            body(&r).contains("\"a.txt\"") && body(&r).contains("\"sub\""),
            "{}",
            body(&r)
        );
        assert_eq!(approver.0.load(Ordering::SeqCst), 0, "reads don't ask");
        let _ = std::fs::remove_dir_all(host);
    }

    #[tokio::test]
    async fn a_base_star_star_grant_lets_the_directory_be_listed() {
        let (_, host, _) = setup(false, any_druid());
        let mut mounts = BTreeMap::new();
        mounts.insert("/app/data".to_owned(), host.to_string_lossy().to_string());
        let t = RealmTools::new(
            vec!["file:///app/data/**".into()],
            Some(vec!["file:///app/data/**".into()]),
            Arc::new(FileAccess {
                mounts,
                in_container: false,
            }),
            Arc::new(DenyAll),
        );
        for url in ["file:///app/data/", "file:///app/data"] {
            let r = t
                .list_files(&call("list_files", json!({ "directory_url": url })))
                .await;
            assert!(body(&r).contains("\"a.txt\""), "{url}: {}", body(&r));
        }
        let r = t
            .read_file(&call(
                "read_file",
                json!({"file_url": "file:///app/data/a.txt"}),
            ))
            .await;
        assert_eq!(body(&r), "hello");
        let _ = std::fs::remove_dir_all(host);
    }

    #[tokio::test]
    async fn traversal_symlinks_and_unmounted_paths_are_refused() {
        let (t, host, _) = setup(true, any_druid());
        let r = t
            .read_file(&call(
                "read_file",
                json!({"file_url": "file:///app/data/../../etc/passwd"}),
            ))
            .await;
        assert!(
            r.is_error == Some(true) && body(&r).contains("denied"),
            "{}",
            body(&r)
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", host.join("sub/escape")).unwrap();
            let r = t
                .read_file(&call(
                    "read_file",
                    json!({"file_url": "file:///app/data/sub/escape/hosts"}),
                ))
                .await;
            assert!(
                body(&r).contains("resolves outside its mount"),
                "{}",
                body(&r)
            );
        }

        let t2 = RealmTools::new(
            vec!["file:///srv/**".into()],
            any_druid(),
            Arc::new(FileAccess::default()),
            Arc::new(AllowAll),
        );
        let r = t2
            .read_file(&call("read_file", json!({"file_url": "file:///srv/x"})))
            .await;
        assert!(
            body(&r).contains("not on a provisioned mount"),
            "{}",
            body(&r)
        );
        let _ = std::fs::remove_dir_all(host);
    }

    #[tokio::test]
    async fn writes_need_approval_and_the_druids_grant() {
        let (t, host, approver) = setup(false, any_druid());
        let w = call(
            "write_file",
            json!({"file_url": "file:///app/data/new/b.txt", "content": "x"}),
        );
        let r = t.write_file("1", &w).await;
        assert!(body(&r).contains("did not approve"));
        assert!(!host.join("new/b.txt").exists());
        assert_eq!(approver.0.load(Ordering::SeqCst), 1);

        let (t, host2, _) = setup(true, any_druid());
        let r = t.write_file("2", &w).await;
        assert_eq!(body(&r), "wrote 1 bytes to file:///app/data/new/b.txt");
        assert_eq!(
            std::fs::read_to_string(host2.join("new/b.txt")).unwrap(),
            "x"
        );

        // An empty druid grant denies even an approved write.
        let (t, host3, approver) = setup(true, Some(vec![]));
        let r = t.write_file("3", &w).await;
        assert!(body(&r).contains("druid-not-granted"), "{}", body(&r));
        assert_eq!(approver.0.load(Ordering::SeqCst), 0, "denied before asking");
        for h in [host, host2, host3] {
            let _ = std::fs::remove_dir_all(h);
        }
    }

    #[tokio::test]
    async fn tools_are_advertised_by_grant_scheme() {
        let (t, host, _) = setup(true, any_druid());
        let names: Vec<String> = ToolProvider::<()>::tools(&t, &())
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["read_file", "list_files", "write_file"]);
        let web = RealmTools::new(
            vec!["https://api.example.com/**".into()],
            any_druid(),
            Arc::new(FileAccess::default()),
            Arc::new(DenyAll),
        );
        let names: Vec<String> = ToolProvider::<()>::tools(&web, &())
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, ["fetch_url"]);
        let r = web
            .fetch_url(
                "1",
                &call("fetch_url", json!({"url": "https://api.example.com/x"})),
            )
            .await;
        assert!(body(&r).contains("did not approve"));
        let r = web
            .fetch_url(
                "2",
                &call("fetch_url", json!({"url": "https://evil.example.net/"})),
            )
            .await;
        assert!(body(&r).contains("elemental-not-granted"), "{}", body(&r));
        let _ = std::fs::remove_dir_all(host);
    }
}
