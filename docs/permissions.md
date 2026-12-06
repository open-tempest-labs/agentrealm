# Permission rules for tools (shared with agentdruids)

Status: v1, 2026-12-05. This document defines how agentrealm and agentdruids
decide whether an agent may call a tool. It is language-neutral. Both
implementations must agree with
[`spec/permission-vectors.json`](../spec/permission-vectors.json), and each
rule below names the vector groups that exercise it. Background is in
DESIGN §8.3 and agentdruids#143.

The policy *data* comes from agentdruids (`druids_core`, later its API):
- server definitions (`tools` patterns);
- realm bindings (`realms.mcp_servers`, or legacy `realmBindings`);
- agent grants (`mcpTools`, `resourceAccess`).

These rules only say how to evaluate that data.

## 1. Tool patterns

Server definitions' `tools` and the tool part of `mcpTools` entries.
*(vectors: `toolPattern`)*

- `*` matches any run of characters, including none. **Every other character
  is literal**, including `.`, `+`, `|`, `(` and `[`.
- The whole tool name must match.

> agentdruids today turns these into a regular expression without escaping,
> so other regex metacharacters are live. Fix: escape them.

## 2. Location patterns

`resourceAccess` grants: `allowedLocations` ∪ `allowedFilePaths` ∪
`allowedUrls`. *(vectors: `locationPattern`)*

- `**` matches any run of characters, including `/`.
- `*` matches any run of characters within one segment (no `/`).
- `?` matches exactly one character. This includes `/`, which is agentdruids'
  behaviour and is kept for parity.
- **Every other character is literal.**
- **Exact match:** a pattern with no wildcards matches only the identical
  location.
- **Directory rule:** a pattern ending in `/**/*` matches its base and
  anything under it. The base itself uses the normal grammar above, so
  wildcards in it work:
  - `file:///app/data/**/*` matches `file:///app/data` and
    `file:///app/data/x/y`;
  - `file:///app/*/**/*` matches `file:///app/data` and
    `file:///app/data/a.txt`.

> agentdruids today compares the base as **literal text**. A wildcard base
> therefore misses the base directory and its direct children, and only
> matches deeper paths. Fix: treat the base with the normal grammar,
> optionally followed by `/` and anything.
- The whole location must match.

## 3. Location normalization

Before matching, the requested location is **normalized**. Matching the raw
string is not allowed. *(vectors: `normalize`)*

- Only `file:///…` (empty host), `http://…` and `https://…` locations are
  valid. Anything else is denied as `invalid-location`.
- Normalization follows the WHATWG URL standard:
  - dot segments (`.`, `..`, and percent-encoded `%2e%2e`) are resolved;
  - the scheme and host are lowercased;
  - default ports are dropped;
  - the result is serialized.

  `file:///app/data/../../etc/passwd` becomes `file:///etc/passwd`.
- Patterns are matched against the **normalized serialization**.
- **Runtime confinement (file tools):** the pure rules above cannot see
  symlinks. A file tool must also resolve the real path (following symlinks)
  of the target, or of its nearest existing parent for writes, and **re-check
  the policy against it** before touching the filesystem.

> agentdruids today matches the raw string and then lets the filesystem
> resolve `..`, so a `file:///app/data/**` grant admits paths outside
> `/app/data`. Fix: normalize, then match, then confine.

`file:///` always means **the runtime evaluating the grant**: the container
path in Docker deployments, where volume mounts map it to host data (DESIGN
§8.4).

## 4. MCP tool decision

A call to tool `tool` on server `server` by an Elemental in a session.
*(vectors: `mcpDecision`)* The checks run in order, and the **first failure
is the reason**:

1. **`realm-not-reachable`:** the Elemental's bound realm is not among the
   session principal's realms (DESIGN §7). This check only applies when a
   principal is present. Orchestrated calls without one skip it.
2. **`server-not-bound`:** `server` is not bound to the Elemental's realm.
3. **`tool-not-offered`:** `server` is unknown, or none of its `tools`
   patterns match `tool` (§1).
4. **`not-granted`:** no `mcpTools` entry grants it. An entry grants it when it
   is `server:pattern` (split at the **first** `:`), its server equals
   `server`, and the pattern matches `tool` (§1).
   - A **legacy bare entry** (no `:`) grants `tool` on **any** bound server if
     it equals `tool` exactly. Such grants are **allowed with a warning** by
     default. In `reject` mode they don't count, and if one was the only
     possible grant the reason is **`legacy-name-rejected`**.

Druids do not hold MCP grants of their own. A druid's MCP reach is the realms
it reaches (check 1).

## 5. File/URL tool decision

A file or URL tool on `location` by an Elemental, with the session's assumed
druid. *(vectors: `locationDecision`)* The checks run in order:

1. **`invalid-location`:** the location fails normalization (§3).
2. **`elemental-not-granted`:** no pattern in the Elemental's
   `resourceAccess` matches (§2).
3. **`druid-not-granted`:** there is an assumed druid (embodied mode) and no
   pattern in **its** `resourceAccess` matches. **An empty druid
   `resourceAccess` grants nothing**, so the call is denied (decided
   2026-12-05). The effective permission is Elemental ∩ druid.

Without a druid (e.g. engine-orchestrated calls carrying no embodied
principal), only checks 1–2 apply.

> agentdruids does not enforce druid `resourceAccess` yet. Adopting rule 5.3
> there is part of turning on session-layer enforcement.

## Changing these rules

Change this document and `spec/permission-vectors.json` together, bump
`version` in the vectors, and land the change in **both** repositories' test
suites.
