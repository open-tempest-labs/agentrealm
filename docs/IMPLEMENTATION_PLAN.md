# agentrealm — Implementation Plan

Companion to [DESIGN.md](DESIGN.md). Each phase ends with something runnable and
tested under docker-compose against a running agentdruids stack.

## Phase 0 — Scaffold ✅ (2026-12-04)
- [x] Cargo workspace (edition 2024, MSRV 1.95) with 8 crates.
- [x] Dependencies resolved and compiling:
  - oi-kit 0.1.0-alpha.16
  - rmcp 3.12
  - agent-client-protocol 2.x (pinned by oi-kit)
  - a2a-lf 0.4 / a2a-server-lf 0.6
  - a2ui-types 0.3
  - sqlx 0.9, axum 0.8
- [x] `realm-core` domain model mirroring `druids_core`, with `ModelBinding` resolution (unit tested).
- [x] `realm-store` read-only Postgres queries for realms, elementals and model configurations.
- [x] `realm-runtime` catalog and session registry with per-session instance isolation (unit tested).
- [x] `agentrealm serve`: `/healthz`, `/readyz` and a scaffold A2A agent card. `agentrealm config`.
- [x] Dockerfile and docker-compose on the external agentdruids network.

## Phase 1 — Catalog against the real database
- [ ] Integration test: a compose profile or testcontainers with an agentdruids
      `init.sql` snapshot. Load a realm and its elementals; assert on parsed JSONB.
- [ ] Prompt composition: global → elemental type → realm `promptLayer` →
      `agentExtension`. Mount agentdruids `prompts/` read-only.
- [ ] Load MCP server definitions from mounted `config/mcp-servers.json` and
      realm bindings.
- [ ] Session reaper for `session_idle_timeout_secs`.
- [ ] `ApiRealmStore` against `GET /api/realms/:slug/bundle` with ETag polling
      (blocked on agentdruids#138; `PgRealmStore` stays for local dev).
      Swap the mounted `mcp-servers.json` for DB-backed definitions once
      agentdruids#137 lands.

## Phase 2 — GDK agent loop in `ElementalInstance` (core done 2026-12-04)
- [x] oi-kit `MachineSession`, `SessionLoader`, `EffectHandler` and `Effect`
      over an in-memory conversation (`realm-runtime/src/agent.rs`).
- [x] Provider factory: Ollama/`local`, OpenAI, Anthropic; keys from env
      (`realm-runtime/src/provider.rs`).
- [x] `StateMachine`: system-prompt op → `ToolOperation` (empty until phase 3)
      → `MaxTurnsOperation` (`agenticLoop.maxIterations`) → `InferenceRunner`.
- [x] Layered system prompt: global → elemental → realm `promptLayer` →
      `agentExtension`, by ordered concatenation (`prompt.rs`).
- [x] `agentrealm run <elemental> "<prompt>"` streams a turn. Verified against
      live agentdruids data on `gemma4:31b`, both natively and in docker-compose.
- [ ] Event fan-out: GDK `AgentEvent` → `tokio::broadcast` of `RealmEvent` per
      session, which feeds A2A, ACP and A2UI.
- [ ] `CompactionOperation` driven by `agenticLoop.contextStrategy`.
- [ ] Prompt parity with agentdruids `PromptComposer` (sections, extension
      points, immutable sections), via the agentdruids#138 bundle.
- [ ] Test with a scripted `Provider`: multi-turn conversation per instance,
      cancellation, max-turns.

## Phase 2b — ACP local interface (pulled ahead of A2A/MCP, 2026-12-04)
Done before the engine-facing interfaces because it needs nothing from
agentdruids (no auth, registration or metadata API), and it exercises the same
session, streaming and cancellation paths that A2A and MCP will reuse.
- [x] `agentrealm acp`: stdio ACP agent (protocol v1, ACP crate 2.2):
      `initialize`, `session/new`, `session/set_mode`, `session/prompt`,
      `session/cancel`.
- [x] Session modes = hosted Elementals. Each keeps its own conversation within
      the realm session.
- [x] GDK events → `agent_message_chunk` / `agent_thought_chunk` updates.
- [x] Per-turn cancellation (`ElementalInstance::cancel_turn`), with a
      scripted-provider test.
- [x] `agentrealm chat [-e <elemental>]`: terminal ACP client that spawns
      `agentrealm acp`. Verified multi-turn against `gemma4:31b`.
- [ ] Tool calls → `tool_call` / `tool_call_update`; approvals →
      `session/request_permission` (with phase 3).
- [ ] `session/load` and `session/list` once sessions persist.
- [ ] Verify with Zed or another external ACP client.

## Phase 2c — Access model: assuming a druid (done 2026-12-05; DESIGN §7)
- [x] OAuth device authorization grant (`agentrealm login`): credential cache
      (0600), refresh, userinfo validation, internal-issuer back channel
      (`realm-auth`).
- [x] Dex public client `agentrealm`, with `/dex/device/callback` plus a
      reserved PKCE loopback (agentdruids `docker/dex/config.yaml`).
- [x] Grants through `RealmStore`: user by OIDC issuer+subject; assumable
      druids from user grants, group grants and admins; `accessibleRealms` in
      either stored shape.
- [x] `Principal {user, druid, realms ∩ hosted, mode}` on every
      `RealmSession`. Elementals outside its realms are refused (tested).
- [x] Embodied mode: druid directing context, `/brief`, shared contributions
      between Elementals (`prompt::directing_context`).
- [x] ACP: terminal auth method plus `auth_required`; druid via
      `_meta.agentrealm.druid` or `acp --as`; modes limited to reachable
      Elementals; `/brief` advertised as an available command.
- [x] `chat --as`, `run --as`, `whoami`, `logout`. Verified end-to-end against
      Dex and live grants (granted, refused, logged-out → login, admin),
      natively and in Docker.
- [ ] Browser PKCE login (loopback `http://127.0.0.1:8765/callback`).
- [ ] Local JWT/JWKS validation with `aud`/`azp` checks; userinfo only to enrich.
- [ ] API-backed grants (agentdruids#138) with delegated tokens (KnoxIDF).
- [ ] Audit records: user → druid → Elemental → node, with acting mode.

## Phase 3 — Tools, permissions and provisioning (DESIGN §8)
Order matters: the rules come first, then provisioning (so nodes can be made
ready), then the tools that depend on both.

**3a. Permission rules (parity with agentdruids)** (done 2026-12-05)
- [x] `docs/permissions.md`: written rules (§8.3). Grammar, normalization,
      escaping, legacy bare names, Elemental ∩ druid; empty druid = deny.
- [x] `spec/permission-vectors.json` v1: 64 cases across tool patterns,
      location patterns, normalization, MCP decisions and location decisions,
      including traversal, escaping and legacy-name cases.
- [x] `realm-policy` crate: pure matchers plus `check_mcp` / `check_location`,
      with conformance tests that load the vectors.
- [x] Model: full `resourceAccess` (`allowedLocations` ∪ `allowedFilePaths` ∪
      `allowedUrls`) on Elementals and druids.
- [ ] Propose the vectors to agentdruids so both suites run them
      (agentdruids#143).

**3b. Provisioning: `install`, `upgrade`, `status` (one reconcile engine)**
- [x] Manifest model (`realm-provision`): policy settings, rules version,
      minimum agentrealm version, servers with locality, models, secrets and
      paths. Its content hash ignores warnings and source.
- [x] Interim manifest generation from `druids_core` plus `mcp-servers.json`.
      Locality is inferred (and flagged as inferred) until definitions
      declare it; models are resolved through named configs; mount paths come
      from `file:///` grants (nested ones collapsed).
- [x] Reconcile engine: manifest vs the per-realm lock plus observation
      (Ollama models, secrets present) → classified plan.
- [x] `install` / `upgrade [--plan]`:
      - gather is interactive (secrets without echo) or from an answers
        file; non-interactive runs refuse without `--yes`;
      - apply: Ollama pulls (streamed), a 0600 secrets file, the lock,
        `compose.override.yml`;
      - removals are applied;
      - verify.
- [x] Verify: rules handshake plus a conformance self-test (bundled vectors),
      models, secrets, mount paths, server reachability.
- [x] `status`: not installed / up to date / upgrade available / degraded /
      blocked.
- [x] The runtime reads provisioned secrets (the environment takes
      precedence). Unknown config keys are rejected by name.
- [x] Verified end-to-end on live data (native and Docker): install, drift →
      degraded, refusal without inputs, upgrade with answers, unbinding →
      removals; the hash is identical across environments.
- [ ] Run the self-test against the deployment's own vectors once served
      (#143); replace generation with the served manifest (#138).
- [ ] Drift surfaced in `/readyz`, `whoami` and the chat banner (not only
      `status`); periodic polling in `serve`.
- [ ] Automated install of node-local servers from install specs. For now
      the operator runs them and provides the endpoint.
- [ ] Docker: apply `compose.override.yml` from the host side (today it is
      written in the state volume).
- [ ] Report the applied manifest hash and rules version in the registration
      lease (with phase 4 / #139).
- [ ] Later: an A2UI front end for gather, plan and verify, plus
      agent-assisted diagnosis.

**3c. Tools**
- [x] Native realm tools: `read_file`, `write_file`, `list_files`,
      `fetch_url` (agentdruids parameter names; `realm-runtime/src/tools.rs`).
      - Checked by `realm-policy`: Elemental ∩ druid.
      - Paths resolve only inside provisioned mounts (native: lock host paths;
        container: container paths).
      - The real path is re-checked after following symlinks.
      - Directories are checked as `…/`, so `base/**` allows listing `base`.
      - Each URL redirect hop is re-checked.
- [x] Approvals (decided 2026-12-06): reads run automatically; writes and URL
      fetches ask through ACP `session/request_permission`. `chat` prompts
      `allow? [y/N]`; `run` denies unless `--approve`.
- [x] ACP: tool requests and results become `tool_call` and
      `tool_call_update` (kind, status, output); `chat` renders ⚙ / ✓ / ✗.
- [x] Verified live on `gemma4:31b`: list → read → write; approve and reject
      in chat.
- [x] Provisioning UX, found while trying it:
      - mount prompts say "directory on this machine to mount at …";
      - a default under `state_dir`, missing directories created, clear
        errors when one can't be;
      - recorded-but-missing sources are asked for again;
      - `--reconfigure` re-asks every input.
- [ ] `process_files_batch`; tool approvals configurable per agent via
      agentdruids' `toolPermissions`.
- [ ] MCP client per locality: `anywhere` (direct), `central` (via the druids
      MCP gateway), `node` (local instance from `install`).
- [ ] Bridge allowed tools into the GDK `ToolOperation` per Elemental instance.
      Every call is checked against the session principal.
- [ ] `search_worldtree` once agentdruids#140 lands.

## Phase 4 — Engine-facing interfaces (A2A + MCP server)
- [ ] Inbound auth: verify engine-minted, per-activity delegated JWTs
      (`aud` = this node) against the agentdruids JWKS. Interim: a named
      service token. See DESIGN §9.
- [ ] Outbound auth to agentdruids: a `private_key_jwt` assertion signed with
      the node's card key. Interim: a named service token.
- [ ] RFC 9728 protected-resource metadata for `/mcp`.
- [ ] A2A: typed agent card from `realm-a2a`; `message/send` and `message/stream`
      mapped to sessions and turns; `tasks/get` and `tasks/cancel`.
- [ ] MCP server at `/mcp`: `execute_task`, `receive_message`, `check_status`,
      `list_elementals`.
- [ ] Self-registration (DESIGN §6.6): signed A2A card with the `realm-host`
      extension, `POST /api/realm-nodes/registrations`, lease renewal at TTL/3,
      re-registration with backoff, and deregistration on shutdown.
- [ ] **agentdruids side** (agentdruids#139): registration API,
      `realm_placements`, and a remote dispatch branch in
      `AgentService.executeAgentPrompt` / `sendToAgent`.
- [ ] End-to-end: a PlantUML workflow step in agentdruids executes on agentrealm.

## Phase 4b — WorldTree access (DESIGN §6.7)
- [ ] `WorldTreeClient`: search and document reads across global ∪ hosted realms;
      writes to hosted realms only. The client also clamps requested realms to
      the hosted set.
- [ ] Realm-native Elemental tools: `search_worldtree`, `get_document`,
      `write_realm_document`.
- [ ] Server-side scope enforcement and realm-scoped writes depend on
      agentdruids#140. Until then, read-only with client-side clamping.

## Phase 6 — A2UI
- [ ] Event → surface mapping: activity progress, results, input or approval forms.
- [ ] Deliver as A2A artifacts and ACP updates; render with a reference A2UI renderer.

## Phase 7 — Hardening and operations
- [ ] OIDC bearer validation; RFC 8693 token exchange for delegated principals.
- [ ] `/metrics` (Prometheus), OpenTelemetry tracing, Grafana dashboard.
- [ ] Read-only Postgres role and a remote-host compose override.
- [ ] Load test: many concurrent sessions × elementals; backpressure and limits.

## Dependency risks
| Risk | Mitigation |
|---|---|
| oi-kit is alpha with weekly churn | Exact version pins; GDK types confined to `realm-runtime`. |
| ACP pinned to 2.x by `goose-acp-types` | Track oi-kit releases; move to ACP 5.x when it does. |
| A2A Rust SDK is young (0.x) | Keep A2A types inside `realm-a2a`; the protocol is JSON-RPC, so we can fall back to hand-written types. |
| A2UI has no official Rust SDK | `a2ui-types` (serde-only) isolated in `realm-a2ui`. |
