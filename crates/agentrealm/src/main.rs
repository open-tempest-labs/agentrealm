//! agentrealm: a remote activity/compute realm for the agentdruids workflow engine.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Context;
use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use clap::{Parser, Subcommand};
use realm_auth::{CredentialStore, OidcClient};
use realm_core::RealmConfig;
use realm_core::access::{ActingMode, Principal};
use realm_core::session::{ActivityRequest, SessionOrigin};
use realm_runtime::{
    RealmCatalog, RuntimeSettings, SessionRegistry, UserAccess, gdk_agent::events::AgentEvent,
    resolve_access,
};
use realm_store::PgRealmStore;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

mod provision;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Path to a TOML config file (env vars `AGENTREALM_*` override it).
    #[arg(long, short, env = "AGENTREALM_CONFIG")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the realm node: A2A + MCP over HTTP (default).
    Serve,
    /// Serve the ACP local interface over stdio (for editors and ACP clients).
    Acp {
        /// Druid to assume when the ACP client doesn't choose one.
        #[arg(long = "as", value_name = "DRUID")]
        druid: Option<String>,
    },
    /// Interactive terminal chat: act as a druid and address its realms'
    /// Elementals (an ACP client that spawns `agentrealm acp`).
    Chat {
        /// Druid to assume (defaults to the only eligible one).
        #[arg(long = "as", value_name = "DRUID")]
        druid: Option<String>,
        /// Elemental slug to start with.
        #[arg(long, short)]
        elemental: Option<String>,
    },
    /// Run one prompt against an Elemental, acting as a druid (dev tool).
    Run {
        /// Druid to assume (defaults to the only eligible one).
        #[arg(long = "as", value_name = "DRUID")]
        druid: Option<String>,
        /// Approve tool calls that need approval (writes, URL fetches);
        /// without it they are denied, since there's no one to ask.
        #[arg(long)]
        approve: bool,
        /// Elemental slug (must be in a realm the druid reaches).
        elemental: String,
        /// The task for the Elemental.
        prompt: String,
    },
    /// Log in with an OAuth device code (open the URL, enter the code).
    Login,
    /// Forget the cached login.
    Logout,
    /// Show the logged-in user and the druids they may assume on this node.
    Whoami,
    /// Provision a hosted realm on this node: fetch its requirements, plan,
    /// gather inputs, apply, verify.
    Install {
        realm: String,
        /// Answers file (TOML: [secrets], [mounts], [endpoints]) for headless use.
        #[arg(long)]
        answers: Option<PathBuf>,
        /// Apply automatic changes without asking.
        #[arg(long, short)]
        yes: bool,
        /// Ask for every input again (mounts, endpoints, secrets), offering
        /// the current values.
        #[arg(long)]
        reconfigure: bool,
    },
    /// Reconcile an installed realm with the deployment's current requirements.
    Upgrade {
        realm: String,
        /// Show the classified plan only; change nothing.
        #[arg(long)]
        plan: bool,
        #[arg(long)]
        answers: Option<PathBuf>,
        #[arg(long, short)]
        yes: bool,
        /// Ask for every input again (mounts, endpoints, secrets), offering
        /// the current values.
        #[arg(long)]
        reconfigure: bool,
    },
    /// Provisioning state of the hosted realms (drift, missing inputs).
    Status { realm: Option<String> },
    /// Print the effective configuration and exit.
    Config,
}

struct AppState {
    config: RealmConfig,
    catalog: Arc<RealmCatalog>,
    sessions: SessionRegistry,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config = RealmConfig::load(cli.config.as_deref()).context("loading configuration")?;

    // Logs go to stderr so `acp` can own stdout.
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    match cli.command.unwrap_or(Command::Serve) {
        Command::Serve => serve(config).await,
        Command::Acp { druid } => acp(config, druid).await,
        Command::Chat { druid, elemental } => {
            let mut agent_args = Vec::new();
            if let Some(path) = &cli.config {
                agent_args.push("-c".to_owned());
                agent_args.push(path.display().to_string());
            }
            realm_acp::chat::run(realm_acp::chat::ChatOptions {
                exe: std::env::current_exe().context("locating agentrealm executable")?,
                agent_args,
                elemental,
                druid,
            })
            .await
        }
        Command::Run {
            druid,
            approve,
            elemental,
            prompt,
        } => run_once(config, druid, approve, elemental, prompt).await,
        Command::Login => login(config).await,
        Command::Logout => {
            let store = CredentialStore::new(&config.auth);
            if store.clear(&config.auth)? {
                println!("Logged out of {}", config.auth.issuer);
            } else {
                println!("Not logged in to {}", config.auth.issuer);
            }
            Ok(())
        }
        Command::Whoami => whoami(config).await,
        Command::Install {
            realm,
            answers,
            yes,
            reconfigure,
        } => {
            provision::reconcile(
                &config,
                &realm,
                provision::Mode::Install,
                provision::Options {
                    answers,
                    yes,
                    reconfigure,
                },
            )
            .await
        }
        Command::Upgrade {
            realm,
            plan,
            answers,
            yes,
            reconfigure,
        } => {
            provision::reconcile(
                &config,
                &realm,
                provision::Mode::Upgrade { plan_only: plan },
                provision::Options {
                    answers,
                    yes,
                    reconfigure,
                },
            )
            .await
        }
        Command::Status { realm } => provision::status(&config, realm).await,
        Command::Config => {
            println!("{config:#?}");
            Ok(())
        }
    }
}

async fn serve(config: RealmConfig) -> anyhow::Result<()> {
    let catalog = load_catalog(&config).await?;
    if let Err(e) = catalog.refresh().await {
        // Start anyway; /readyz reports not-ready until a refresh succeeds.
        tracing::warn!(error = %e, "initial realm catalog load failed");
    }

    let shutdown = CancellationToken::new();
    spawn_catalog_refresh(
        catalog.clone(),
        Duration::from_secs(config.database.refresh_secs),
        shutdown.clone(),
    );

    let state = Arc::new(AppState {
        sessions: SessionRegistry::new(
            runtime_settings(&config),
            config.limits.max_concurrent_sessions,
            shutdown.clone(),
        ),
        catalog,
        config,
    });

    let app = Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(readyz))
        .route("/.well-known/agent-card.json", get(agent_card))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind(&state.config.http.bind)
        .await
        .with_context(|| format!("binding {}", state.config.http.bind))?;
    tracing::info!(bind = %state.config.http.bind, realms = ?state.config.realms, "agentrealm listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.cancel();
        })
        .await?;
    Ok(())
}

/// Runtime settings, including secrets provisioned by `install`.
fn runtime_settings(config: &RealmConfig) -> RuntimeSettings {
    let mut settings = RuntimeSettings::from_config(config);
    let state = realm_provision::NodeState::new(config.state_dir());
    match state.load_secrets() {
        Ok(secrets) => settings.secrets = secrets,
        Err(e) => tracing::warn!(error = %e, "could not read provisioned secrets"),
    }
    // Provisioned mounts of every installed realm: where file:/// paths live.
    let mut mounts = std::collections::BTreeMap::new();
    for realm in state.locked_realms() {
        if let Ok(Some(lock)) = state.load_lock(&realm) {
            mounts.extend(lock.mounts);
        }
    }
    settings.files = Arc::new(realm_runtime::tools::FileAccess {
        mounts,
        in_container: realm_runtime::tools::FileAccess::detect_container(),
    });
    settings
}

async fn load_catalog(config: &RealmConfig) -> anyhow::Result<Arc<RealmCatalog>> {
    let store = PgRealmStore::connect(&config.database.url, config.database.max_connections)
        .await
        .context("configuring database pool")?;
    Ok(Arc::new(RealmCatalog::new(
        Arc::new(store),
        config.realms.clone(),
    )))
}

async fn acp(config: RealmConfig, druid: Option<String>) -> anyhow::Result<()> {
    let catalog = load_catalog(&config).await?;
    catalog.refresh().await.context("loading realm catalog")?;
    let sessions = Arc::new(SessionRegistry::new(
        runtime_settings(&config),
        config.limits.max_concurrent_sessions,
        CancellationToken::new(),
    ));
    let realm = realm_acp::AcpRealm::new(
        catalog,
        sessions,
        OidcClient::new(config.auth.clone())?,
        CredentialStore::new(&config.auth),
        druid,
    );
    realm_acp::serve_stdio(realm).await?;
    Ok(())
}

async fn login(config: RealmConfig) -> anyhow::Result<()> {
    let oidc = OidcClient::new(config.auth.clone())?;
    let device = oidc.start_device_login().await?;
    println!("To log in to {}:", config.auth.issuer);
    match &device.verification_uri_complete {
        Some(uri) => println!("  open  {uri}"),
        None => println!("  open  {}", device.verification_uri),
    }
    println!("  code  {}", device.user_code);
    println!("Waiting for approval (expires in {}s)…", device.expires_in);
    let creds = oidc.finish_device_login(&device).await?;
    let store = CredentialStore::new(&config.auth);
    store.save(&creds)?;
    println!(
        "Logged in as {} (credentials: {})",
        creds.email.as_deref().unwrap_or(&creds.subject),
        store.path().display()
    );
    Ok(())
}

/// The logged-in user's access on this node (requires a cached login).
async fn user_access(config: &RealmConfig, catalog: &RealmCatalog) -> anyhow::Result<UserAccess> {
    let oidc = OidcClient::new(config.auth.clone())?;
    let identity = oidc
        .current_identity(&CredentialStore::new(&config.auth))
        .await?;
    Ok(resolve_access(catalog.store().as_ref(), catalog.realm_slugs(), &identity).await?)
}

async fn whoami(config: RealmConfig) -> anyhow::Result<()> {
    let catalog = load_catalog(&config).await?;
    let access = user_access(&config, &catalog).await?;
    println!(
        "{} (roles: {})",
        access.user.label(),
        access.user.roles.join(", ")
    );
    println!("Hosted realms: {}", config.realms.join(", "));
    if access.druids.is_empty() {
        println!("No assumable druid reaches a realm hosted on this node.");
    }
    for d in &access.druids {
        println!(
            "  may assume {:<30} → realms here: {}",
            d.druid.slug,
            d.realms.join(", ")
        );
    }
    Ok(())
}

async fn run_once(
    config: RealmConfig,
    druid: Option<String>,
    approve: bool,
    elemental: String,
    prompt: String,
) -> anyhow::Result<()> {
    use std::io::Write;

    let catalog = load_catalog(&config).await?;
    catalog.refresh().await.context("loading realm catalog")?;
    let principal: Principal = user_access(&config, &catalog)
        .await?
        .assume(druid.as_deref(), ActingMode::Embodied)?;
    eprintln!(
        "acting as {} · realms: {}",
        principal.label(),
        principal.realms.join(", ")
    );
    let sessions = SessionRegistry::new(runtime_settings(&config), 1, CancellationToken::new());
    let session = sessions.open(SessionOrigin::Local, principal).await?;
    let instance = session.elemental(&catalog, &elemental).await?;
    let model = &instance.resolved().model;
    eprintln!(
        "session {} · {} @ {} · {}/{}",
        session.id,
        elemental,
        instance.resolved().realm.slug,
        model.provider,
        model.model
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let printer = tokio::spawn(async move {
        let mut out = std::io::stdout();
        while let Some(event) = rx.recv().await {
            if let AgentEvent::Message(m) = event
                && m.is_user_visible()
            {
                for c in &m.content {
                    if let realm_runtime::gdk_providers::conversation::message::MessageContent::ToolResponse(r) = c {
                        let out_text = match &r.tool_result {
                            Ok(res) => res
                                .content
                                .iter()
                                .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                                .collect::<Vec<_>>()
                                .join(" "),
                            Err(e) => e.message.to_string(),
                        };
                        let short: String = out_text.chars().take(300).collect();
                        let _ = writeln!(out, "[result] {short}");
                    }
                    if let Some(req) = c.as_tool_request()
                        && let Ok(call) = &req.tool_call
                    {
                        let args = call.arguments.clone().map(serde_json::Value::Object);
                        let _ =
                            write!(out, "\n[tool] {} {}\n", call.name, args.unwrap_or_default());
                    }
                }
                let _ = write!(out, "{}", m.as_concat_text());
                let _ = out.flush();
            }
        }
    });

    let approver: Arc<dyn realm_runtime::tools::Approver> = if approve {
        Arc::new(realm_runtime::tools::AllowAll)
    } else {
        Arc::new(realm_runtime::tools::DenyAll)
    };
    let request = ActivityRequest {
        elemental: elemental.clone(),
        task_description: prompt,
        parameters: serde_json::Value::Null,
        context: Default::default(),
    };
    let result = tokio::select! {
        r = session.run_turn(&catalog, &elemental, &request, approver, tx) => r?,
        _ = tokio::signal::ctrl_c() => {
            session.cancel();
            anyhow::bail!("cancelled");
        }
    };
    printer.await?;
    println!();
    eprintln!(
        "tokens in/out: {}/{} · tool calls: {}",
        result.input_tokens, result.output_tokens, result.tool_calls
    );
    sessions.close(session.id).await;
    Ok(())
}

fn spawn_catalog_refresh(catalog: Arc<RealmCatalog>, every: Duration, stop: CancellationToken) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tick.tick() => {
                    if let Err(e) = catalog.refresh().await {
                        tracing::warn!(error = %e, "realm catalog refresh failed");
                    }
                }
            }
        }
    });
}

async fn readyz(State(s): State<Arc<AppState>>) -> (StatusCode, Json<serde_json::Value>) {
    let db = s.catalog.store().ping().await.is_ok();
    let realms = s.catalog.hosted().await.len();
    let ready = db && realms == s.config.realms.len();
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = serde_json::json!({
        "database": db,
        "realmsLoaded": realms,
        "realmsConfigured": s.config.realms.len(),
        "activeSessions": s.sessions.len().await,
    });
    (code, Json(body))
}

/// Minimal A2A agent card: one skill per hosted Elemental. Replaced by the
/// typed card from `realm-a2a` in phase 4.
async fn agent_card(State(s): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let skills: Vec<_> = s
        .catalog
        .hosted()
        .await
        .into_iter()
        .flat_map(|h| {
            let realm = h.realm.slug.clone();
            h.elementals.into_values().map(move |e| {
                serde_json::json!({
                    "id": e.slug,
                    "name": e.name,
                    "description": e.description.unwrap_or_default(),
                    "tags": [format!("realm:{realm}"), "elemental"],
                })
            })
        })
        .collect();
    Json(serde_json::json!({
        "name": s.config.node_id,
        "description": "agentrealm remote realm node for agentdruids",
        "url": s.config.http.public_url,
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": { "streaming": true },
        "defaultInputModes": ["text/plain", "application/json"],
        "defaultOutputModes": ["text/plain", "application/json"],
        "skills": skills,
    }))
}
