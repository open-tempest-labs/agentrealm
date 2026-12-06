# agentrealm — Design

Status: draft v0.1 (2026-12-04)

## 1. Purpose

agentrealm is a **remote activity/compute realm** for the agentdruids workflow
engine (`../agentdruids-dev`). The engine dispatches activities to it so that
work can run:

- on additional compute;
- close to the data and resources it needs;
- in isolation, keeping domain-specific knowledge out of the central deployment;
- on separate nodes for any other operational reason.

A node hosts one or more agentdruids **realms**, and runs the **Elementals**
bound to them in-process. Each session gets fresh Elemental instances, so many
sessions can run at once without sharing state.

## 2. Context: what agentdruids has today

Findings from the agentdruids codebase that shape this design:

| Topic | agentdruids today | Consequence for agentrealm |
|---|---|---|
| Realm | A logical domain workspace (`druids_core.realms`): policies, a prompt layer (`configuration.promptLayer`) and bound MCP servers (`mcp_servers`). Not a compute location. | A node *hosts* realms by slug. Placement (which node runs which realm) is a new concept. |
| Elemental | A row in `druids_core.agents` with `type='elemental'`, bound to one realm through `realm_access.boundRealmId`. Model is set by `llm_config` (optionally `modelConfigId` → `model_configurations`); tools by `mcp_tools` patterns; prompt by `prompt_config`. | Read these rows directly and treat them as read-only. |
| Execution seam | `AgentService.executeAgentPrompt(agentId, {prompt, sessionId, collaborationContext})` is the single place an activity runs. | The engine branches here and calls agentrealm when the agent's realm is placed remotely. |
| External agent contract | `docs/goose-integration-architecture.md`: MCP tools `execute_task {taskDescription, parameters, context{sessionId, stepId, previousOutputs}}`, `receive_message`, `check_status`, plus `GET /health`. | We implement this contract, so the engine's existing MCP client can call a realm with no new code. |
| Push channel | None; progress is observable only by polling. | A2A streaming (SSE) and `check_status` cover both styles. |
| Auth | `INTERNAL_SERVICE_TOKEN` bearer tokens (interim) and OIDC; RFC 8693 token exchange is the stated target. | Start with the service token; design for token exchange. |
| Protocols | MCP server and client are implemented in TypeScript. A2A, ACP and A2UI are roadmap/design only. | agentrealm is the first A2A/ACP/A2UI implementation in the system. |

## 3. Architecture

```
                 agentdruids host (docker-compose, published ports)
   ┌───────────────────────────────────────────────────────────────┐
   │ druids-app (engine)        druids-postgres                    │
   │  executeAgentPrompt ──┐     (source of truth)                 │
   └───────────────────────┼──────────────▲────────────────────────┘
            A2A / MCP      │              │ read-only SQL (published :5432)
                           ▼              │
   ┌──────────────────────────────────────┴────────────────────────┐
   │ agentrealm node                                               │
   │                                                               │
   │  Interfaces           realm-a2a   realm-mcp(server)  realm-acp│
   │  (axum :7700 / stdio)    │            │                 │     │
   │                          └─────┬──────┴─────────────────┘     │
   │                                ▼                              │
   │  realm-runtime   SessionRegistry ──► RealmSession             │
   │                                       └─► ElementalInstance   │
   │                                             (GDK StateMachine)│
   │                  RealmCatalog ◄── realm-store (sqlx, read-only)│
   │                                                               │
   │  Outbound        realm-mcp(client) ──► realm-bound MCP servers│
   │                  GDK providers ──► node-host Ollama, cloud APIs│
   │  UI              realm-a2ui: session events ──► A2UI surfaces │
   └───────────────────────────────────────────────────────────────┘
```

### 3.1 Crates

| Crate | Responsibility |
|---|---|
| `realm-core` | Domain model mirroring `druids_core` (`Realm`, `ElementalDefinition`, `LlmConfig`, `ModelBinding`, …), session and activity types, configuration (figment: TOML plus `AGENTREALM_*` env), errors. Depends on no protocol crates. |
| `realm-store` | The `RealmStore` trait and a Postgres implementation (sqlx 0.9). **Read-only**: never migrates or writes `druids_core`. |
| `realm-runtime` | `RealmCatalog` (snapshot of hosted realms and Elementals, refreshed periodically), `SessionRegistry` / `RealmSession`, and `ElementalInstance`, which wraps the GDK agent loop. |
| `realm-mcp` | MCP server (streamable HTTP at `/mcp`, plus stdio) and MCP client for realm-bound tool servers. Built on rmcp 3.x. |
| `realm-a2a` | A2A server: agent card, task lifecycle and streaming. Uses the a2aproject Rust SDK (`a2a-lf`, `a2a-server-lf`). |
| `realm-acp` | ACP agent over stdio for local clients (editors, the goose CLI). |
| `realm-a2ui` | Maps session events to A2UI messages. Isolated so nothing else depends on A2UI types. |
| `agentrealm` | The binary: CLI (`serve`, `acp`, `config`), wiring, HTTP router, health endpoints. |

## 4. Source of truth and the catalog

- A node is configured with `realms = [<slug>, …]`. At startup, and every
  `database.refresh_secs`, it loads:
  - `druids_core.realms WHERE slug_id = ?`
  - `druids_core.agents WHERE type='elemental' AND status='active' AND realm_access->>'boundRealmId' = ?`
- `model_configurations` rows are resolved when an instance is created. A named
  configuration overrides inline `llm_config` fields; this logic is
  `ModelBinding::resolve`.
- Running sessions keep the definitions they were created with. A refresh
  affects only new instances.
- MCP server definitions currently live in an agentdruids **file**
  (`config/mcp-servers.json`), not in the database. Until agentdruids moves them
  into a table (agentdruids#137), a node mounts that file read-only.

### 4.1 Metadata source: API (target) vs direct DB (interim)

**Decision:** nodes get realm metadata through the agentdruids API and never
connect to Postgres across hosts. `RealmStore` has two implementations:

| Impl | When | Notes |
|---|---|---|
| `PgRealmStore` (exists) | Local and co-located compose development only | Read-only SQL against `druids_core`. |
| `ApiRealmStore` (planned) | Default for any real deployment | `GET /api/realms/:slug/bundle`: one versioned document with the realm, full bound-elemental definitions, model configurations, MCP server definitions and prompt layers. `If-None-Match` → 304 makes polling cheap. |

The current API has gaps that block `ApiRealmStore`, tracked as
agentdruids#138:
- no strict `boundRealmId` listing with full definitions;
- `toolPermissions` and `version` missing from responses;
- no prompt-layer endpoint;
- no change detection;
- no realm-scoped service principal.

Until it lands, keep `PgRealmStore`.

## 5. Sessions and Elemental instances

- `SessionRegistry` holds `RealmSession`s keyed by `RealmSessionId` (UUIDv7) and
  enforces `limits.max_concurrent_sessions`.
- A `RealmSession` creates its `ElementalInstance`s lazily, one per Elemental
  slug, and never shares them across sessions. Unit tests cover this.
- Cancellation is hierarchical: node shutdown → session → instance, using
  `tokio_util::CancellationToken`.
- An engine session maps to a realm session through
  `SessionOrigin::Engine { coordination_session_id }`. Later activities in the
  same coordination session reuse it, so an Elemental keeps its conversation
  across workflow steps. A session closes when the engine says so, or after
  `session_idle_timeout_secs`.

### 5.1 The agent loop (GDK / oi-kit)

The Goose Development Kit is published as **oi-kit** (`oi-kit-agent`,
`oi-kit-providers`, `oi-kit-provider-types`, currently `0.1.0-alpha.16`, MSRV
1.95). It provides building blocks rather than a finished agent. Each
`ElementalInstance` assembles a `StateMachine` from these steps:

1. `ToolOperation`: the realm-bound MCP tools (filtered by the Elemental's
   `mcp_tools` patterns) plus realm-native tools (`get_step_content`
   equivalents built from `previousOutputs`).
2. `InferenceRunner`: an oi-kit provider built from the `ModelBinding`. The
   mapping from agentdruids provider names to GDK providers is
   `ollama` → Ollama, `openai` → OpenAI, `anthropic` → Anthropic, and
   `local` → OpenAI-compatible or the `local-inference` feature.
3. `MaxTurnsOperation`, set from `llmConfig.agenticLoop.maxIterations`
   (default `limits.max_turns`), and `CompactionOperation`.

agentrealm supplies the session-side traits oi-kit expects: `MachineSession`,
`SessionLoader`, `EffectHandler` and an `Effect` type. The conversation lives
in memory inside the instance. The streamed agent events are the single feed
for A2A task updates, ACP `session/update` notifications and A2UI surfaces.

**System prompt.** This node rebuilds agentdruids' layered prompt: global →
`elemental` type → realm `promptLayer` → `prompt_config.agentExtension`. The
global and type layers are files in agentdruids (`prompts/`). We vendor or mount
them and track drift; see §12.

## 6. Interfaces

### 6.1 A2A (engine → realm), primary
- `GET /.well-known/agent-card.json`: one **skill per hosted Elemental**
  (`id = slug`, tags `realm:<slug>`, `elemental`). A scaffold exists today.
- `message/send` and `message/stream`: create or continue a task. The message
  carries the `ActivityRequest` (`elemental`, `taskDescription`, `parameters`,
  `context{sessionId, stepId, previousOutputs}`) as a data part.
  - `contextId` maps to the engine coordination session, and therefore to the
    realm session.
  - The task maps to one activity turn.
- Streaming status and artifact events supply the push channel agentdruids lacks
  today. Task results are text and data artifacts; A2UI surfaces travel as an
  additional artifact type.

### 6.2 MCP server (engine or any MCP client → realm)
- Streamable HTTP at `/mcp`, and stdio through `agentrealm mcp` (later).
- Tools follow the agentdruids external-agent contract: `execute_task`,
  `receive_message`, `check_status` and `list_elementals`. The engine can then
  register a node as a "shadow agent" (`deployment.networkInfo.endpoint`)
  without new transport code.

### 6.3 MCP client (realm → tool servers)
- rmcp clients (streamable HTTP and child process), one pool per realm, shared
  across sessions. Tool *visibility* and every call are checked per Elemental
  instance and session principal (§8.3).
- How a node reaches a server depends on the server's **locality** (§8.2).
  Node-local servers and credentials are set up by `agentrealm install` (§8.5).

### 6.4 ACP (local → realm)
- `agentrealm acp` serves the Agent Client Protocol (v1) over stdio for
  editors and ACP clients.
  - `session/new` opens a `RealmSession` with `SessionOrigin::Local`.
  - **Session modes are the hosted Elementals.** `session/set_mode` switches the
    active Elemental, and each Elemental keeps its own conversation within the
    session.
  - `session/prompt` runs one turn of the active Elemental off the dispatch
    loop. GDK events stream as `agent_message_chunk` and `agent_thought_chunk`.
  - `session/cancel` cancels only the in-flight turn.
- `agentrealm chat` is the default terminal interface. It is a small ACP
  *client* that spawns `agentrealm acp`, so the terminal path uses exactly the
  protocol external clients use.
- The version is pinned to **agent-client-protocol 2.x**, because oi-kit's
  `goose-acp-types` pins `agent-client-protocol-schema =1.9.1`. ACP 5.x requires
  schema `=1.22.0`, and the two cannot coexist in one build.

### 6.5 A2UI
- `realm-a2ui` turns session events into A2UI messages (spec v0.9.x, using the
  `a2ui-types` crate): a progress surface per activity, result rendering, and
  input-request forms when tool approval or user input is needed.
- These messages are delivered as A2A artifacts and ACP updates. Nothing else in
  the realm depends on A2UI types, matching agentdruids' rule that "Druids must
  never depend on A2UI types".

### 6.6 Registration with the engine (agentdruids#139)

No published standard defines push registration with liveness.
- **A2A v1.0** standardizes discovery: the well-known card, signed cards
  (JWS+JCS, §8.4) and extensions (§4.4.4). It explicitly leaves registry APIs
  unspecified. Its registry proposal (a2aproject/A2A#741) was closed in favour of
  AI Catalog and ARD, and neither covers liveness.
- AGNTCY ADS, IETF ANS, the MCP Registry and the vendor registries all index
  agents **by A2A card**. None defines heartbeats.

So agentrealm takes identity and capabilities from A2A, the shape of the
registration call from RFC 7591, and an explicit lease from the engine:

1. **Card.**
   - An A2A v1.0 agent card with one skill per hosted Elemental.
   - A custom extension
     `{uri: "https://agentdruids.dev/ext/realm-host/v1", required: false, params: {nodeId, realms}}`.
   - Signed with JWS over JCS, with `kid`/`jku`. Node keys come from config or a mounted secret.
2. **Register.** `POST {engine}/api/realm-nodes/registrations {agentCardUrl}`.
   - The engine fetches the card and verifies its signature, origin and host grants.
   - It returns `{registrationId, leaseTtlSecs, renewUrl}`.
3. **Renew.** `PUT renewUrl` every TTL/3 with the card ETag. A failed renewal
   triggers re-registration with backoff. On shutdown the node deregisters.
4. **Authority.** Following #741's invariant ("the registry observes; it never
   grants authority"), which realms a node may host is an admin grant in
   agentdruids. The card's claim is not enough.

The engine then records `realm_placements` and dispatches activities for
placed realms over A2A `message/stream`, falling back to the MCP
`execute_task` tool.

An optional AI Catalog document (`/.well-known/ai-catalog.json`) can list the
node's agents for ARD-style discovery later.

### 6.7 WorldTree access (agentdruids#140)

Elementals on a node use the central WorldTree with the same scope policy as
in-engine elementals:
- **Read:** `global` ∪ the node's hosted realm(s) ∪ session research realms
  that have grants.
- **Write:** the node's hosted realm(s) only.
- `global` is the "universal" scope; there is no separate universal scope.

- **Interface.** A `WorldTreeClient` in `realm-runtime`, exposed to Elementals
  as realm-native tools: `search_worldtree`, `get_document`, and
  `write_realm_document`/ingest. It is backed by the agentdruids WorldTree API,
  or by its MCP tools (`search_corpus`, …).
- **Server-side enforcement is required.** Today the scope policy is applied
  only on the engine's in-process tool path. The REST API takes realms from the
  caller and only admins can write. agentdruids#140 asks for:
  - principal-bound scope resolution;
  - a non-admin, realm-scoped write path for realm-node principals;
  - per-realm write grants with audit (node, elemental, session).
- **Defence in depth on the node.** The client also clamps requested realms to
  the hosted set. This is not the security boundary.
- **Locality (agentdruids#134).** For local-only realms, the node may keep a
  node-local WorldTree for its own realm and still read `global` centrally. The
  tool contract is the same either way.

## 7. Access model: assuming a Druid

Decided 2026-12-05. agentrealm keeps agentdruids' central rule: **a user never
holds realm access directly.** An admin grants "user U may assume druid D"
(`user_assumable_druids`, or `group_assumable_druids` via
`user_group_memberships`; admins may assume any druid). U's reach is D's
`realmAccess`. Reaching an Elemental requires assuming a druid whose realms
include the Elemental's bound realm.

### 7.1 Two acting modes, one enforcement

| Mode | Who coordinates | Actor chain (RFC 8693 shape) | Entry point |
|---|---|---|---|
| **Orchestrated** | The druid LLM in the engine, directing Elementals from a session prompt (fire and forget) | `sub=user, act={druid}`: the druid acts for the user | A2A / MCP from the engine (phase 4) |
| **Embodied** | The **user, acting as the druid**, talking to Elementals turn by turn | `sub=druid, act={user}`: the user acts *as* the druid (assumed-role / impersonation shape) | ACP: `agentrealm chat`, editors |

Both modes produce the same **principal** on the realm session:
`{user, druid, realms = druid.accessibleRealms ∩ realms hosted here, mode}`.
Every Elemental lookup is checked against `realms`; tools, WorldTree and A2A
will check the same principal. Only attribution differs, and audit records
the mode.

### 7.2 Embodiment ("summoning" the druid)

An interactive session is not a single fire-and-forget prompt. The user takes
the druid's role:
1. **Authenticate:** an OAuth **device authorization grant** (RFC 8628)
   against the agentdruids issuer (Dex in dev; KnoxIDF later). It works in a
   terminal, over SSH and on headless nodes. **Browser PKCE** (loopback
   redirect) will follow for desktop clients; the Dex client already reserves
   `http://127.0.0.1:8765/callback`.
2. **Assume a druid:** one session = one druid
   (`agentrealm chat --as <druid>`, or the only eligible one). Only druids the
   user may assume **and** that reach at least one realm hosted on this node
   are eligible.
3. **Address Elementals directly.** The session modes are the Elementals in the
   druid's reachable realms only.
4. **Directing context.** Nothing consumes the druid's effective prompt as a
   system prompt any more, because the user is the druid. Instead, every
   Elemental turn gets a *directing context* section **alongside** (never
   replacing) the Elemental's own prompt layers:
   - the druid's identity (name, description, specialization);
   - its own guidelines (`promptConfig.agentExtension`, falling back to
     `llmConfig.systemPrompt`);
   - the **session brief** (`/brief …`), the equivalent of the druids-UI
     session prompt, carried for the whole session;
   - **shared contributions**: the latest output of each *other* Elemental in
     the session. This replaces the druid's own job of carrying step outputs
     between Elementals (`previousOutputs` / `get_step_content`).

   **Risk:** a druid's guidelines may contain coordinator mechanics
   ("delegate…", "use get_step_content"). If that confuses Elementals, druids
   get an explicit directing-context field.
5. **Later:** `/orchestrate <prompt>` could summon the druid to run
   autonomously inside the session (orchestrated mode, same enforcement).

### 7.3 Where grants come from

Grant resolution goes through the `RealmStore` interface: who the user is
(`users` by OIDC issuer+subject, with roles), which druids they may assume, and
those druids' realms.
- **Interim:** the implementation reads `druids_core` directly. It enforces
  the gate for honest clients, but whoever holds the node's DB credentials can
  bypass it, so **don't run a shared node for untrusted users in this mode**.
  In practice the node operator and the user are often the same person.
- **Target:** an implementation backed by the agentdruids API (agentdruids#138)
  with delegated tokens (KnoxIDF). Authority then comes from the user's token,
  not from the node's configuration, and the session, ACP and enforcement code
  is unchanged.
- User tokens are validated through the issuer's userinfo endpoint (as
  agentdruids does today), with local JWKS/`aud` validation to follow. The
  dev Dex client is the public client `agentrealm`.

## 8. Tools, permissions and provisioning

Decided 2026-12-05. MCP servers are defined centrally, and a realm node is
usually a different machine. The node also runs a different agent loop from
the engine, so it doesn't inherit agentdruids' built-in tools. This section
defines how a node gets the same tools, under the same permissions, and stays
on par.

### 8.1 Where tools come from

| agentdruids tool | On a realm node |
|---|---|
| `read_file`, `write_file`, `list_files`, `process_files_batch` | **Native Rust realm tools.** They must run where the data is, which is the point of a node. |
| `fetch_url` | Native Rust realm tool. |
| `search_worldtree` | Realm tool backed by the agentdruids WorldTree API (§6.7, agentdruids#140). |
| `get_step_content` | Covered by shared session contributions (§7.2). |
| `message_agent`, `delegate_task`, `assign_simple_task` | Not offered in embodied mode, where the user coordinates. Revisit with orchestrated mode. |
| `travel_to_realm` and other druid navigation | Not applicable: the session's druid and realms are fixed when it opens. |
| MCP servers bound to the realm | rmcp clients, according to the server's locality (§8.2). |

### 8.2 MCP server locality

A server definition says where the server can run. This is a new field in
the central definition (agentdruids#137).

| Locality | Meaning | How a node reaches it | Credentials |
|---|---|---|---|
| `anywhere` | The same endpoint from any machine (SaaS, a shared service) | Directly | On the node: from its environment now, delegated later |
| `central` | Runs with the agentdruids deployment (host-relative URL, druids network, stdio on the druids host) | **Through the druids MCP gateway**, so central enforcement and credentials still apply | Stay central |
| `node` | Must run on the node, next to the data | The definition is a **template** (container image, package command or binary plus args). The node runs its own instance, set up by `install` (§8.5). | On the node |

The node checks each server bound to its realms (connect, then `tools/list`)
as part of `install`, and keeps reporting status in `/readyz`, in `whoami`,
in the chat banner, and later in its A2A card. Placement (agentdruids#139) can
therefore avoid nodes that lack a required node-local server, instead of
failing mid-workflow.

### 8.3 Permissions: the same rules, kept on par

**The rules.** A tool call is allowed only if **every** check passes:

- **MCP tool `server:tool`:**
  1. `server` is bound to the Elemental's realm (`realms.mcp_servers`, or
     legacy `realmBindings`);
  2. the server definition's `tools` patterns include `tool`;
  3. the Elemental's `mcpTools` include `server:pattern` matching `tool`;
  4. the Elemental's realm is within the session principal's realms.
- **File/URL tool on `location`:** the Elemental's `resourceAccess`
  (`allowedLocations` ∪ `allowedFilePaths` ∪ `allowedUrls`) matches
  `location`, **and** so does the assumed druid's `resourceAccess`.

  The effective permission is **Elemental ∩ druid**: in embodied mode the user
  acts within the druid's limits. **An empty druid `resourceAccess` grants
  nothing** (decided 2026-12-05, least privilege). agentdruids should adopt the
  same rule when it turns on session-layer enforcement.

The rules are written out precisely in [`docs/permissions.md`](permissions.md)
and implemented by the `realm-policy` crate.

**Pattern grammar** (same as agentdruids `ResourceAccessValidator`):
- `*` matches within a path segment, `**` across segments, `?` one character.
- `base/**/*` also matches `base` itself.
- Tool patterns use `*` only.

**Deliberate tightenings.** agentrealm enforces these, and agentdruids should
adopt them too:
- **Canonicalize before matching.** Resolve `.`/`..` and symlinks to the real
  path, then match, then confine access to mounted roots. Matching the raw
  string lets `file:///app/data/../../etc/passwd` pass a
  `file:///app/data/**` grant.
- **Escape tool patterns.** Only `*` is a wildcard; every other character is
  literal.
- **Legacy bare tool names** in `mcpTools` (without `server:`) match that tool
  on any server. agentrealm accepts them for compatibility, logs a warning,
  and an operator can reject them.

**Staying on par.** "The rules" means three things, and each travels
differently:
- **Policy data** (grants, realm bindings, server `tools` patterns) is reloaded
  continuously from agentdruids by the catalog refresh. It needs neither
  install nor upgrade.
- **Policy settings** (deployment-wide modes such as legacy bare names
  warn/reject) are imported through the manifest (§8.5), so both systems run
  in the same mode.
- **Rule semantics** are code on each side. They are kept equal as follows:

1. **One source of policy data:** the agentdruids database, later the API
   (#137/#138). agentrealm never keeps a second copy.
2. **One written definition of the rules**, with a shared
   `permission-vectors.json` of cases and expected results. Both repos run it
   in their tests, so a change made in only one fails CI.
3. **A rules version handshake.** agentdruids declares the vectors version it
   implements, and the node declares the versions it supports. On a mismatch,
   `install`/`upgrade` stops and names what to upgrade, rather than silently
   evaluating different rules.
4. **A conformance self-test at install and upgrade.** The node fetches
   agentdruids' `permission-vectors.json` and runs it against its own
   `realm-policy`, proving parity for *that* deployment, not just in CI.
5. **Later, a shared policy engine** (e.g. Cedar, native in Rust with JS
   bindings; its principal/action/resource model fits "user as druid on an
   Elemental's tools"). The semantics then become data that can be imported,
   and the version handshake and vectors carry over unchanged.

### 8.4 Paths: `file:///` means "this runtime"

A `file:///` grant names a path in the runtime that evaluates it, as the URI
scheme implies. In Docker the **container path is the logical name**, and the
**compose volume mount is the mapping**: `file:///app/data/reports` means the
same thing in druids-app and in an agentrealm container, and each deployment
decides which host data sits behind it. There is no new syntax for users.

- `install` derives the container paths a realm's grants refer to and asks
  where they live on this host, e.g. "this realm needs `/app/data/reports`".
  It then writes the mounts.
- **Native (non-Docker) runs:** `file:///app/data` is the host's real path.
  Either run realms with file grants in Docker, or map path prefixes in the
  node config (the same idea as a mount).
- **Several realms in one container** share its mounts. Keep them apart with a
  path convention (`/app/data/<realm>/…`) or one container per realm; `install`
  enforces the chosen rule.
- Paths are always canonicalized and confined to mounted roots (§8.3).

### 8.5 Provisioning: `agentrealm install <realm>`

A node is made ready by **installing** a realm from the central deployment,
not by hand.

**One requirements manifest, two consumers.** agentdruids' domain-bundle
design (`docs/domain-bundles.md`) already defines a *requirements manifest*.
It is generated by interrogating definitions at export and satisfied by a
*gathering wizard* at import. Provisioning a node is the same pattern, sourced
from the central deployment rather than a registry. The shared manifest gains
node fields:

| Kind | Manifest fields |
|---|---|
| MCP servers | locality; install spec (remote URL / container image / package command); required secrets (**names only**); required mounts; network needs; health check |
| Models | provider + model per Elemental (native Ollama: `ollama pull`; cloud providers: which API keys must exist) |
| Prompt layers | until they're served via the API |
| Paths | the container paths referenced by `resourceAccess` grants (§8.4) |

The manifest is generated, not hand-written, and is served with the realm
bundle (agentdruids#138). The shared format is proposed in agentdruids#143.

**Flow:**
1. **Fetch** the manifest.
2. **Plan:** show what will be installed, pulled and mounted.
3. **Gather:** secrets, host paths, choices. Interactive, or from an answers
   file for headless/SSH/CI use.
4. **Apply:**
   - write secrets to the node's secret store (env file for now);
   - generate a compose override with images and mounts;
   - pull models.
5. **Verify:**
   - rules version handshake and conformance self-test (§8.3);
   - connect to each server and list its tools; health checks;
   - model presence.

**What changes when.** Keeping upgrades rare depends on this split:
- **Runtime data** (grants, definitions, prompt layers, realm bindings that
  need nothing new installed) is hot-reloaded by the catalog refresh.
- **Provisioning requirements** (servers to install, secrets, mounts, models,
  rules version, minimum agentrealm version) change through **upgrade**.

**Install and upgrade are one reconcile operation**: compare what agentdruids
requires now with what this node has applied, then close the gap.
- `install` writes a per-realm **lock file** recording what it applied: the
  manifest content hash, the rules version, and what was installed, pulled and
  mounted.
- `upgrade` **shows a classified plan** against the lock file before applying
  (`--plan` for a dry run):

  | Class | Examples | Handling |
  |---|---|---|
  | Automatic | newer server image, model or prompt-layer update | applied after showing the plan |
  | Needs input | new server needing a secret, new mount | gathered as at install |
  | Removal | server unbound from the realm | stopped, config removed |
  | Blocking | rules version unsupported, agentrealm too old | refused, naming what to upgrade |

- **Drift detection.** A running node polls the manifest hash (cheap with the
  agentdruids#138 ETag) and reports "upgrade available" in `status`,
  `/readyz`, `whoami` and the chat banner. A change that makes the node
  non-compliant (e.g. a newly required secret) marks readiness **degraded**,
  rather than letting tools fail mid-session. Nothing needing input or
  credentials is applied automatically.
- **The engine knows too.** The node reports its applied manifest hash and
  rules version in its registration lease (agentdruids#139), so placement can
  avoid nodes whose requirements are stale.

Commands: `install` (first time), `upgrade` (reconcile, plan first), `status`
(drift report). All three share one engine.

**A2UI front end.** The gather and verify steps map naturally to A2UI surfaces:
forms for secrets and host paths, checklists for the plan and verification.
The same surfaces can serve agentdruids' bundle-import wizard. Where it is
genuinely AI-driven, an agent diagnoses verification failures (port conflicts,
missing models, unreachable servers) and proposes fixes in the same surface.

Rules:
- The deterministic CLI comes first; A2UI is a second front end over the same
  manifest.
- Secrets entered in an A2UI form go straight to the secret store, never into
  a model's context.

## 9. Security


Target identity model (agreed with the agentdruids authentication design):
- **Node → agentdruids:** a `private_key_jwt` assertion (RFC 7523) signed
  with the node's A2A card key (`iss=sub=node_id`, `aud=agentdruids`). The
  resulting principal is `realm-node`, and its hosted realms come from an
  **admin grant**, never from the card.
- **Engine → node:** an RFC 8693-shaped token minted per activity
  (`sub=user`, `act={sub: druid:<id>}`, `aud=<node>`, `session_id`, `realm`,
  scopes; minutes TTL), verified against the agentdruids JWKS.
- **User identity on the node:** the delegated token is presented on
  WorldTree calls, so scope = user grants ∩ session realms ∩ hosted realms.
  Audit records user → druid → elemental → node.
- **Dex** handles human login only. It cannot mint `act`-claim delegation
  tokens, so another token service is needed. **Apache Knox's KnoxIDF** is the
  likely candidate; it covers most of these requirements but has no release
  yet. The decision is **deferred until agentrealm integrates with agentdruids**.
  Until then, keep the token handling behind a small interface so the issuer
  can be swapped.
- **Interim:** a *named* service token per caller. The shared
  `INTERNAL_SERVICE_TOKEN` must not be handed to remote nodes in any
  non-dev deployment.

Current mechanics:

- **Inbound:** a bearer token, initially `engine.service_token` (equal to
  agentdruids `INTERNAL_SERVICE_TOKEN`). OIDC bearer validation follows, using
  the same issuer as agentdruids, and then RFC 8693 token exchange so activities
  run as the delegated principal. The protected MCP resource publishes RFC 9728
  metadata, as `druids-mcp` does.
- **Database:** use a dedicated read-only Postgres role in any deployment beyond
  local development.
- **Tools:** an Elemental sees only the realm's bound MCP servers, filtered by
  `mcp_tools`. File and URL tools are gated by `resource_access.allowedLocations`.
- **Isolation:**
  - Sessions share nothing mutable except MCP client connection pools.
  - One node per sensitive realm is the unit of hard isolation, with a separate
    container and its own credentials.
- **Secrets:** provider and API keys come from env vars, never from the database.

## 10. Deployment (docker-compose)

- **No shared Docker network.** The node reaches agentdruids through
  **published ports** on `DRUIDS_HOST`:
  - Postgres on 5432;
  - the engine on 3000, later.

  `DRUIDS_HOST` defaults to `host.docker.internal` for the same machine; set
  it to the host name or IP for remote nodes. The same compose file serves
  co-located and remote nodes. Verified through the LAN IP.
- **Models:** Ollama runs natively on each node's host
  (`host.docker.internal:11434`). There is no dockerized Ollama; it was
  removed from agentdruids on 2026-12-05. A machine with spare GPU/RAM can
  share its native Ollama on the network, and nodes point
  `providers.ollama_url` at it. Ollama is unauthenticated, so share only on a
  trusted network or behind a bearer-token proxy. Per-model endpoint routing
  (local vs. shared) is a possible enhancement.
- **Image:** multi-stage `docker/Dockerfile` (`rust:1-bookworm` →
  `debian:bookworm-slim`). Non-root, `/healthz` health check, port 7700. The
  port is published on loopback by default; `AGENTREALM_BIND_ADDR=0.0.0.0`
  exposes it to the engine or other hosts.
- **Prompt layers:** mounted from `${AGENTDRUIDS_DIR}/prompts`. Remote nodes
  need a copy until agentdruids#138 serves them.
- **Scale-out:** one compose project per node or realm group, varying
  `AGENTREALM_NODE_ID`, `AGENTREALM_REALMS` and the port.
- **Health:**
  - `/healthz` is liveness.
  - `/readyz` checks the database and that every configured realm is loaded.
- **Interim caveat:** direct DB access across hosts exposes Postgres (dev
  credentials, `scram-sha-256` from any address). The target is the
  agentdruids API (§4.1, agentdruids#138) with node credentials (§9).

## 11. Observability
- `tracing` with `RUST_LOG`, writing logs to stderr; stdout is reserved for
  ACP/MCP stdio.
- Planned: a Prometheus `/metrics` endpoint (agentdruids already runs
  Prometheus/Grafana), with session, turn, token and tool-call counters, and
  OpenTelemetry spans tagged with `coordination_session_id` and `step_id`.

## 12. Open questions

Resolved on 2026-12-04:
- **Placement:** nodes self-register with an A2A card and a lease (§6.6, agentdruids#139).
- **MCP server definitions** move into the database (agentdruids#137).
- **Metadata** comes from the API, not direct database access (§4.1, agentdruids#138).
- **WorldTree:** read global plus own realm, write own realm (§6.7, agentdruids#140).

Still open:
1. Can several nodes host the same realm (load balancing)? Start with one
   active placement per realm.
2. Node signing keys: generation, rotation, and how the engine pins them (`jku` vs pre-shared).
3. **Prompt layers stored as files** (global and type layers). The target is
   to receive them in the agentdruids#138 bundle. In the interim, mount
   `prompts/` read-only.
4. **Result persistence.** Does the realm write contributions back, or does the
   engine persist what it receives? Recommendation: the engine persists what it
   receives. The node never writes realm metadata; its only writes are WorldTree
   writes to its own realm, made through the API (§6.7).
5. **oi-kit is alpha.** Pin exact versions, and wrap GDK types behind
   `realm-runtime` so API churn stays local.
