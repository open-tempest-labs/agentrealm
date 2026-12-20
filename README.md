# agentrealm

A remote activity/compute **realm** for the [agentdruids](../agentdruids-dev)
workflow engine. A node hosts one or more agentdruids realms and runs their
**Elementals** in-process, with fresh instances for every session. The engine
dispatches activities to it so work can run on more compute, close to its data,
or in isolation.

- **Interfaces:** A2A (engine → realm), MCP server and MCP client, ACP (local),
  and A2UI (AI-driven UI).
- **Agent loop:** the Goose Development Kit (oi-kit crates).
- **Source of truth:** the agentdruids Postgres database (`druids_core`), which
  agentrealm reads but never writes.
- **Deployment:** docker-compose, on the agentdruids network.

See [docs/DESIGN.md](docs/DESIGN.md) and [docs/IMPLEMENTATION_PLAN.md](docs/IMPLEMENTATION_PLAN.md).

## Layout

```
crates/
  realm-core      domain model (mirrors druids_core), config, errors
  realm-store     read-only Postgres access (sqlx)
  realm-runtime   realm catalog, sessions, per-session Elemental instances (GDK)
  realm-mcp       MCP server + client (rmcp)
  realm-a2a       A2A server (a2aproject SDK)
  realm-acp       ACP local interface (agent-client-protocol)
  realm-a2ui      A2UI surfaces (a2ui-types)
  realm-auth      OIDC device-code login, credential cache, token validation
  realm-policy    tool permission rules shared with agentdruids (docs/permissions.md)
  agentrealm      binary: serve | acp | chat | run | login | logout | whoami | config
docker/Dockerfile
docker-compose.yml
config/agentrealm.example.toml
```

## Prerequisites

- Rust stable ≥ 1.95 (via rustup), plus `protoc`, `cmake` and `pkg-config`.
  The last three are needed only for optional gRPC A2A and local inference.
- Docker, with the agentdruids stack running (`../agentdruids-dev/scripts/dev.sh start`).

## Build and test

```bash
cargo build
cargo test --workspace
cargo clippy --workspace --all-targets
```

## Install the CLI

```bash
cargo install --path crates/agentrealm --locked      # puts `agentrealm` on PATH (~/.cargo/bin)
export AGENTREALM_CONFIG=$HOME/Projects/agentrealm/config/agentrealm.example.toml   # add to ~/.zshrc
agentrealm config                                     # check the effective configuration
```

Relative paths in the config file (prompts, `mcp-servers.json`) resolve
against the config file's directory, so `agentrealm` works from any
directory. Re-run the `cargo install` after pulling changes.

> Don't alias it to `ar`: that's the system archive tool (`/usr/bin/ar`).

## Run

**Locally**, against agentdruids Postgres exposed on localhost:

```bash
cp config/agentrealm.example.toml config/agentrealm.local.toml   # edit realms = [...]
cargo run -p agentrealm -- -c config/agentrealm.local.toml serve
curl localhost:7700/readyz
curl localhost:7700/.well-known/agent-card.json
```

**Log in, assume a druid, and chat** (ACP under the hood). Access works as in
the druids UI: you never get a realm directly. You assume a **druid** you've
been granted, and act as it (DESIGN §7).

```bash
agentrealm login                 # device code: open the URL, enter the code (dev users: user@druids.dev / druids)
agentrealm whoami                # you, and the druids you may assume on this node
agentrealm chat --as campaign-coordinator-druid -e positioner-elemental
# /elementals · /use <slug> · /brief <text> · /quit · Ctrl-C cancels a turn
```

- `chat` offers only the Elementals in the druid's realms that this node hosts.
- `/brief` sets the session brief, the equivalent of the druids-UI session prompt.
- Every Elemental also sees the druid's guidelines and the other Elementals'
  latest outputs in the session.
- If you're not logged in, `chat` runs the login for you.
- `--as` can be omitted when only one druid is eligible.

**Use from an ACP client** (Zed, JetBrains, …): configure an agent server that
runs `agentrealm -c /path/to/config.toml acp --as <druid>`. The agent advertises
the terminal login method (`agentrealm login`) for clients that support it.

**Run one task against an Elemental** (dev tool: fresh session, streamed output):

```bash
AGENTREALM_REALMS='["launch-visibility"]' \
  cargo run -p agentrealm -- -c config/agentrealm.example.toml \
  run --as campaign-coordinator-druid positioner-elemental "Give a one-line positioning statement for agentrealm"
```

**With docker-compose:**

```bash
cp .env.example .env    # set AGENTREALM_REALMS, DRUIDS_HOST
docker compose up -d --build
docker logs -f agentrealm
docker compose run --rm agentrealm login        # cached in the agentrealm-state volume
docker compose run --rm agentrealm chat --as <druid>
```

No shared Docker network is needed. The container reaches agentdruids on its
published ports at `DRUIDS_HOST` (default `host.docker.internal`, i.e. this
machine), and uses the native Ollama on its own host (`host.docker.internal:11434`;
there is no dockerized Ollama) and mounts `${AGENTDRUIDS_DIR}/prompts` read-only.

> **Linux hosts:** `host.docker.internal` maps to the Docker bridge address
> there, so the native Ollama must listen beyond loopback
> (`OLLAMA_HOST=0.0.0.0:11434` via `systemctl edit ollama`), with port 11434
> firewalled to Docker networks. Docker Desktop (macOS/Windows) reaches the
> host loopback, so no change is needed. agentdruids' README has the full
> recipe ("Ollama on Linux hosts").

## Tools

Elementals get native file and URL tools for the realm's `file:///` and
`http(s)://` grants: `read_file`, `list_files`, `write_file`, `fetch_url`.
Each call is checked against the shared rules (`docs/permissions.md`): the
Elemental's grants ∩ the assumed druid's. A druid with no grants allows
nothing. Files resolve only inside the node's provisioned mounts (see below).

**Reads** run automatically. **Writes and URL fetches ask:** `chat` shows
`⚠ write 120 bytes to file:///…: allow? [y/N]`, and editors get an ACP
permission request. `run` denies them unless you pass `--approve`.

## Provisioning a realm on a node

A node gets ready for a realm by **installing** it from the agentdruids
deployment (DESIGN §8.5). The requirements manifest is generated from the
realm's definitions: models, MCP servers (with locality), secrets, and the
container paths behind `file:///` grants.

```bash
agentrealm status                                  # per realm: not installed / up to date / upgrade available / degraded
agentrealm upgrade launch-visibility --plan        # dry run: the classified plan
agentrealm install launch-visibility               # plan → gather → apply → verify
agentrealm upgrade launch-visibility               # after the deployment changes; shows the plan first
agentrealm install launch-visibility --yes --answers answers.toml   # headless
```

- **Plan classes:**
  - *automatic*: pulls models into the native Ollama;
  - *needs input*: secrets (entered without echo), host paths for mounts,
    endpoints of node-local servers;
  - *removal*: no longer required;
  - *blocking*: unsupported permission-rules version, agentrealm too old,
    Ollama unreachable.
- **Mount inputs** ask for a *directory on this machine* to mount at the
  container path.
  - Enter accepts the default: the recorded value, else
    `<state_dir>/realms/<realm>/mounts/<container path>`.
  - Missing directories are created (natively).
  - Headless runs use the default automatically.
  - A recorded directory that no longer exists is asked for again.
- **Change any input** with `agentrealm upgrade <realm> --reconfigure`, which
  re-asks mounts, endpoints and secrets, showing current values (Enter keeps
  them). An `--answers` file works too.
- **Verify** includes the rules version handshake and a conformance self-test
  (64 shared vectors).
- **State** lives in `state_dir`:
  - a per-realm `lock.json`;
  - `secrets.env` (0600, read by the runtime; the environment wins);
  - `compose.override.yml` with the realm's volume mounts.

Answers file:

```toml
[secrets]
GITHUB_TOKEN = "…"
[mounts]
"/app/data" = "/srv/realm-data"
[endpoints]
local-files = "http://localhost:9000/mcp"
```

## Running on another machine

A node only needs network reach to the agentdruids Postgres (and, later, its API):

1. Clone agentrealm, and copy or clone agentdruids' `prompts/` directory
   (`AGENTDRUIDS_DIR`).
2. Install Ollama natively on the node and pull the models its Elementals use.
   Model execution is local to the node, which is the point of a realm node.
3. Set `DRUIDS_HOST=<agentdruids host>` in `.env` for Docker. Natively, set
   `AGENTREALM_DATABASE__URL=postgresql://…@<agentdruids host>:5432/druids`.
4. `docker compose run --rm agentrealm chat`, or the native `agentrealm chat`.

Caveats:
- To share one machine's inference with nodes that lack headroom, expose its
  native Ollama on the network: `OLLAMA_HOST=0.0.0.0`, or the Ollama app's
  "Expose Ollama to the network" setting. Point nodes at it with
  `AGENTREALM_PROVIDERS__OLLAMA_URL=http://<gpu-host>:11434`. Ollama has no
  authentication, so only do this on a trusted network, or put a bearer-token
  proxy in front (nodes send `OLLAMA_API_KEY` as a bearer token).
- Direct Postgres access across machines is interim and exposes the DB with
  dev credentials. agentdruids#138 replaces it with an API.
- `chat`/`acp` are local (stdio): run them on the node. Remote use from the
  engine comes with A2A/MCP over HTTP (`AGENTREALM_BIND_ADDR=0.0.0.0`).

## Configuration

Settings are read from a TOML file (`-c`), with `AGENTREALM_*` env vars layered
on top. Use `__` for nesting, e.g. `AGENTREALM_DATABASE__URL`, and TOML array
syntax for lists, e.g. `AGENTREALM_REALMS='["research"]'`. Run
`agentrealm config` to print the effective configuration.
