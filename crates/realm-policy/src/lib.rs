//! Tool permission rules, as specified in `docs/permissions.md` and
//! conformance-tested against `spec/permission-vectors.json` (shared with
//! agentdruids).
//!
//! Pure functions only: no I/O. File tools must additionally resolve the real
//! path of their target and re-check it ([`check_location`]) before touching
//! the filesystem (rules §3, runtime confinement).

use std::{collections::HashMap, fmt};

use regex::Regex;
use url::Url;

/// Why a call was denied. The kebab-case names are the vectors' reason codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    RealmNotReachable,
    ServerNotBound,
    ToolNotOffered,
    NotGranted,
    LegacyNameRejected,
    InvalidLocation,
    ElementalNotGranted,
    DruidNotGranted,
}

impl Denial {
    pub fn code(self) -> &'static str {
        match self {
            Denial::RealmNotReachable => "realm-not-reachable",
            Denial::ServerNotBound => "server-not-bound",
            Denial::ToolNotOffered => "tool-not-offered",
            Denial::NotGranted => "not-granted",
            Denial::LegacyNameRejected => "legacy-name-rejected",
            Denial::InvalidLocation => "invalid-location",
            Denial::ElementalNotGranted => "elemental-not-granted",
            Denial::DruidNotGranted => "druid-not-granted",
        }
    }
}

impl fmt::Display for Denial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow { warnings: Vec<String> },
    Deny(Denial),
}

impl Decision {
    fn allow() -> Self {
        Decision::Allow {
            warnings: Vec::new(),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Decision::Allow { .. })
    }
}

// ---------------------------------------------------------------- patterns

fn compile(regex: &str) -> Option<Regex> {
    Regex::new(&format!("^{regex}$")).ok()
}

/// Rules §1: `*` is the only wildcard; everything else is literal.
pub fn tool_pattern_matches(pattern: &str, tool: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    let re: Vec<String> = pattern.split('*').map(regex::escape).collect();
    compile(&re.join(".*")).is_some_and(|r| r.is_match(tool))
}

/// Rules §2: `**` crosses `/`, `*` stays within a segment, `?` is one
/// character; everything else is literal. A trailing `/**/*` also matches
/// its base. `location` must already be normalized ([`normalize_location`]).
pub fn location_pattern_matches(pattern: &str, location: &str) -> bool {
    if location == pattern {
        return true;
    }
    let (pattern, directory) = match pattern.strip_suffix("/**/*") {
        Some(base) => (base, true),
        None => (pattern, false),
    };
    let mut re = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                re.push_str(".*");
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push('.'),
            other => re.push_str(&regex::escape(&other.to_string())),
        }
    }
    if directory {
        re.push_str("(?:/.*)?");
    }
    compile(&re).is_some_and(|r| r.is_match(location))
}

/// Rules §3: accept `file:///` (empty host), `http://` and `https://`, and
/// return the WHATWG-normalized serialization (dot segments resolved, scheme
/// and host lowercased, default ports dropped).
pub fn normalize_location(input: &str) -> Result<String, Denial> {
    let url = Url::parse(input).map_err(|_| Denial::InvalidLocation)?;
    let ok = match url.scheme() {
        "file" => url.host_str().is_none_or(str::is_empty),
        "http" | "https" => url.host_str().is_some_and(|h| !h.is_empty()),
        _ => false,
    };
    if ok {
        Ok(url.to_string())
    } else {
        Err(Denial::InvalidLocation)
    }
}

// --------------------------------------------------------------- decisions

/// How legacy bare `mcpTools` entries (no `server:`) are treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LegacyBareNames {
    /// Grant, with a warning (agentdruids compatibility).
    #[default]
    Warn,
    /// Ignore them as grants.
    Reject,
}

/// Inputs to an MCP tool decision (rules §4).
pub struct McpCheck<'a> {
    /// Servers bound to the Elemental's realm.
    pub realm_servers: &'a [String],
    /// Server id → its definition's `tools` patterns.
    pub servers: &'a HashMap<String, Vec<String>>,
    pub elemental_realm: &'a str,
    /// The session principal's realms, if there is a principal.
    pub principal_realms: Option<&'a [String]>,
    /// The Elemental's `mcpTools` entries.
    pub mcp_tools: &'a [String],
    pub legacy: LegacyBareNames,
}

pub fn check_mcp(c: &McpCheck<'_>, server: &str, tool: &str) -> Decision {
    if let Some(realms) = c.principal_realms
        && !realms.iter().any(|r| r == c.elemental_realm)
    {
        return Decision::Deny(Denial::RealmNotReachable);
    }
    if !c.realm_servers.iter().any(|s| s == server) {
        return Decision::Deny(Denial::ServerNotBound);
    }
    let offered = c
        .servers
        .get(server)
        .is_some_and(|patterns| patterns.iter().any(|p| tool_pattern_matches(p, tool)));
    if !offered {
        return Decision::Deny(Denial::ToolNotOffered);
    }

    let mut legacy_match = false;
    for entry in c.mcp_tools {
        match entry.split_once(':') {
            Some((s, pattern)) => {
                if s == server && tool_pattern_matches(pattern, tool) {
                    return Decision::allow();
                }
            }
            None => legacy_match |= entry == tool,
        }
    }
    match (legacy_match, c.legacy) {
        (true, LegacyBareNames::Warn) => Decision::Allow {
            warnings: vec![format!(
                "legacy bare mcpTools entry `{tool}` grants it on every bound server; use `{server}:{tool}`"
            )],
        },
        (true, LegacyBareNames::Reject) => Decision::Deny(Denial::LegacyNameRejected),
        (false, _) => Decision::Deny(Denial::NotGranted),
    }
}

/// Rules §5: a file/URL tool on `location`. `druid` is `None` when no druid
/// is embodied; `Some(&[])` (empty grants) denies.
pub fn check_location(elemental: &[String], druid: Option<&[String]>, location: &str) -> Decision {
    let location = match normalize_location(location) {
        Ok(l) => l,
        Err(d) => return Decision::Deny(d),
    };
    let grants = |patterns: &[String]| {
        patterns
            .iter()
            .any(|p| location_pattern_matches(p, &location))
    };
    if !grants(elemental) {
        return Decision::Deny(Denial::ElementalNotGranted);
    }
    if let Some(druid) = druid
        && !grants(druid)
    {
        return Decision::Deny(Denial::DruidNotGranted);
    }
    Decision::allow()
}

/// The vectors this build was tested against, and a runner for any copy of
/// them. `install`/`upgrade` use it for the rules version handshake and the
/// conformance self-test against a deployment's own vectors (DESIGN §8.3).
pub mod conformance {
    use super::*;
    use serde::Deserialize;

    /// `spec/permission-vectors.json` as of this build.
    pub const BUNDLED_VECTORS: &str = include_str!("../../../spec/permission-vectors.json");

    /// Rules versions this implementation conforms to.
    pub const SUPPORTED_VERSIONS: &[u32] = &[1];

    #[derive(Debug, Clone)]
    pub struct Report {
        pub version: u32,
        pub cases: usize,
        /// One line per failed case; empty means full conformance.
        pub failures: Vec<String>,
    }

    impl Report {
        pub fn passed(&self) -> bool {
            self.failures.is_empty()
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Vectors {
        version: u32,
        tool_pattern: Vec<PatternCase>,
        location_pattern: Vec<LocationPatternCase>,
        normalize: Vec<NormalizeCase>,
        mcp_decision: Vec<McpCase>,
        location_decision: Vec<LocationCase>,
    }

    #[derive(Deserialize)]
    struct PatternCase {
        pattern: String,
        tool: String,
        #[serde(rename = "match")]
        matches: bool,
    }

    #[derive(Deserialize)]
    struct LocationPatternCase {
        pattern: String,
        location: String,
        #[serde(rename = "match")]
        matches: bool,
    }

    #[derive(Deserialize)]
    struct NormalizeCase {
        input: String,
        output: Option<String>,
        #[serde(default)]
        error: bool,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct McpCase {
        name: String,
        realm_servers: Vec<String>,
        servers: HashMap<String, Vec<String>>,
        elemental_realm: String,
        principal_realms: Option<Vec<String>>,
        mcp_tools: Vec<String>,
        server: String,
        tool: String,
        legacy_bare_names: Option<String>,
        expect: String,
        #[serde(default)]
        warnings: usize,
    }

    #[derive(Deserialize)]
    struct LocationCase {
        name: String,
        elemental: Vec<String>,
        druid: Option<Vec<String>>,
        location: String,
        expect: String,
    }

    fn outcome(d: &Decision) -> String {
        match d {
            Decision::Allow { .. } => "allow".into(),
            Decision::Deny(r) => format!("deny:{r}"),
        }
    }

    /// Run every case in a vectors document against this implementation.
    /// `Err` means the document itself could not be read.
    pub fn run(vectors_json: &str) -> Result<Report, String> {
        let v: Vectors = serde_json::from_str(vectors_json).map_err(|e| e.to_string())?;
        let mut failures = Vec::new();
        let mut cases = 0;
        let mut check = |ok: bool, what: String| {
            cases += 1;
            if !ok {
                failures.push(what);
            }
        };

        for c in &v.tool_pattern {
            let got = tool_pattern_matches(&c.pattern, &c.tool);
            check(
                got == c.matches,
                format!("toolPattern {} vs {}: got {got}", c.pattern, c.tool),
            );
        }
        for c in &v.location_pattern {
            let got = location_pattern_matches(&c.pattern, &c.location);
            check(
                got == c.matches,
                format!("locationPattern {} vs {}: got {got}", c.pattern, c.location),
            );
        }
        for c in &v.normalize {
            let got = normalize_location(&c.input);
            let ok = match &got {
                Ok(out) => !c.error && c.output.as_deref() == Some(out.as_str()),
                Err(_) => c.error,
            };
            check(ok, format!("normalize {}: got {got:?}", c.input));
        }
        for c in &v.mcp_decision {
            let legacy = match c.legacy_bare_names.as_deref() {
                Some("reject") => LegacyBareNames::Reject,
                _ => LegacyBareNames::Warn,
            };
            let input = McpCheck {
                realm_servers: &c.realm_servers,
                servers: &c.servers,
                elemental_realm: &c.elemental_realm,
                principal_realms: c.principal_realms.as_deref(),
                mcp_tools: &c.mcp_tools,
                legacy,
            };
            let d = check_mcp(&input, &c.server, &c.tool);
            let warnings_ok = match &d {
                Decision::Allow { warnings } => warnings.len() == c.warnings,
                Decision::Deny(_) => true,
            };
            check(
                outcome(&d) == c.expect && warnings_ok,
                format!("mcpDecision '{}': got {d:?}, want {}", c.name, c.expect),
            );
        }
        for c in &v.location_decision {
            let d = check_location(&c.elemental, c.druid.as_deref(), &c.location);
            check(
                outcome(&d) == c.expect,
                format!(
                    "locationDecision '{}': got {}, want {}",
                    c.name,
                    outcome(&d),
                    c.expect
                ),
            );
        }
        Ok(Report {
            version: v.version,
            cases,
            failures,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn bundled_vectors_pass() {
            let report = run(BUNDLED_VECTORS).expect("vectors parse");
            assert!(SUPPORTED_VERSIONS.contains(&report.version));
            assert!(report.cases >= 64, "only {} cases ran", report.cases);
            assert!(report.passed(), "failures:\n{}", report.failures.join("\n"));
        }

        #[test]
        fn a_wrong_expectation_is_reported() {
            let doc = r#"{"version":1,"toolPattern":[{"pattern":"a","tool":"b","match":true}],
                "locationPattern":[],"normalize":[],"mcpDecision":[],"locationDecision":[]}"#;
            let report = run(doc).unwrap();
            assert_eq!(report.cases, 1);
            assert_eq!(report.failures.len(), 1);
            assert!(run("not json").is_err());
        }
    }
}
