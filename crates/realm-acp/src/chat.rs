//! `agentrealm chat`: a minimal terminal ACP client.
//!
//! Spawns `agentrealm acp` and drives it over ACP. You act as the assumed
//! druid (DESIGN §7.2); lines are prompts to the addressed Elemental. If the
//! agent reports `auth_required`, chat runs its advertised terminal login
//! (`agentrealm login`) and retries. Commands:
//! - `/elementals`: list Elementals the druid reaches (session modes)
//! - `/use <slug>`: address another Elemental
//! - `/brief <text>`: set the session brief (handled by the agent)
//! - `/quit`
//!
//! Ctrl-C cancels a running turn; at the prompt it exits.

use std::io::Write;
use std::path::PathBuf;

use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, ConnectionTo, Responder,
    schema::ProtocolVersion,
    schema::v1::{
        AuthMethod, CancelNotification, ContentBlock, ErrorCode, InitializeRequest,
        InitializeResponse, NewSessionRequest, NewSessionResponse, PromptRequest,
        RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, SessionId,
        SessionMode, SessionNotification, SessionUpdate, SetSessionModeRequest, StopReason,
        TextContent,
    },
};
use tokio::io::{AsyncBufReadExt, BufReader};

pub struct ChatOptions {
    /// The `agentrealm` executable to spawn as the ACP agent.
    pub exe: PathBuf,
    /// Arguments placed before the `acp` subcommand (e.g. `-c <config>`).
    pub agent_args: Vec<String>,
    /// Elemental to start with; defaults to the agent's first mode.
    pub elemental: Option<String>,
    /// Druid to assume; defaults to the only one eligible.
    pub druid: Option<String>,
}

const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

fn print_flush(s: &str) {
    let mut out = std::io::stdout();
    let _ = write!(out, "{s}");
    let _ = out.flush();
}

/// Whether the last streamed chunk was a thought, so the answer starts on a
/// fresh line after the (dimmed) thinking.
static IN_THOUGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn on_update(n: SessionNotification) {
    use std::sync::atomic::Ordering::Relaxed;
    let text = |chunk: &agent_client_protocol::schema::v1::ContentChunk| match &chunk.content {
        ContentBlock::Text(t) => t.text.clone(),
        _ => String::new(),
    };
    match n.update {
        SessionUpdate::AgentMessageChunk(c) => {
            if IN_THOUGHT.swap(false, Relaxed) {
                print_flush("\n\n");
            }
            print_flush(&text(&c));
        }
        SessionUpdate::AgentThoughtChunk(c) => {
            IN_THOUGHT.store(true, Relaxed);
            print_flush(&format!("{DIM}{}{RESET}", text(&c)));
        }
        _ => {}
    }
}

fn list(modes: &[SessionMode], current: &str) {
    for m in modes {
        let marker = if m.id.to_string() == current {
            "*"
        } else {
            " "
        };
        println!(" {marker} {:<28} {}", m.id.to_string(), m.name);
    }
}

pub async fn run(opts: ChatOptions) -> anyhow::Result<()> {
    let mut config = AcpAgentConfig::new(&opts.exe);
    for a in &opts.agent_args {
        config = config.arg(a);
    }
    config = config.arg("acp");
    let agent = AcpAgent::new(config);
    let outcome = std::sync::Arc::new(std::sync::Mutex::new(None::<anyhow::Error>));
    let failure = outcome.clone();

    agent_client_protocol::Client
        .builder()
        .name("agentrealm-chat")
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                on_update(n);
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            // No realm tools need approval yet; decline anything that asks.
            async move |_req: RequestPermissionRequest,
                        responder: Responder<RequestPermissionResponse>,
                        _cx| {
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            // Keep the REPL's error as-is rather than wrapping it in a JSON-RPC
            // internal error, so the user sees the agent's message plainly.
            *failure.lock().unwrap() = repl(cx, &opts).await.err();
            Ok(())
        })
        .await?;
    match outcome.lock().unwrap().take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Run the agent's advertised terminal login interactively (ACP terminal auth).
async fn terminal_login(opts: &ChatOptions, init: &InitializeResponse) -> anyhow::Result<()> {
    let method = init
        .auth_methods
        .iter()
        .find_map(|m| match m {
            AuthMethod::Terminal(t) => Some(t),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("agent requires login but offers no terminal login"))?;
    println!("{DIM}login required ({}){RESET}", method.name);
    let status = tokio::process::Command::new(&opts.exe)
        .args(&opts.agent_args)
        .args(&method.args)
        .envs(&method.env)
        .status()
        .await?;
    anyhow::ensure!(status.success(), "login failed");
    Ok(())
}

async fn new_session(
    cx: &ConnectionTo<Agent>,
    opts: &ChatOptions,
    init: &InitializeResponse,
) -> anyhow::Result<NewSessionResponse> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut request = NewSessionRequest::new(cwd);
    if let Some(druid) = &opts.druid {
        request.meta = serde_json::json!({"agentrealm": {"druid": druid}})
            .as_object()
            .cloned();
    }
    match cx.send_request(request.clone()).block_task().await {
        Err(e) if e.code == ErrorCode::AuthRequired => {
            terminal_login(opts, init).await?;
            Ok(cx
                .send_request(request)
                .block_task()
                .await
                .map_err(describe)?)
        }
        other => Ok(other.map_err(describe)?),
    }
}

/// ACP errors carry the useful detail in `data`.
fn describe(e: agent_client_protocol::Error) -> anyhow::Error {
    match e.data.as_ref().and_then(|d| d.as_str()) {
        Some(detail) => anyhow::anyhow!("{detail}"),
        None => anyhow::anyhow!("{}", e.message),
    }
}

async fn repl(cx: ConnectionTo<Agent>, opts: &ChatOptions) -> anyhow::Result<()> {
    let init = cx
        .send_request(InitializeRequest::new(ProtocolVersion::V1))
        .block_task()
        .await?;
    let session = new_session(&cx, opts, &init).await?;
    let acting = session
        .meta
        .as_ref()
        .and_then(|m| m.get("agentrealm"))
        .map(|a| {
            let s = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("?").to_owned();
            let realms = a
                .get("realms")
                .and_then(|r| r.as_array())
                .map(|r| {
                    r.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                "{} acting as druid {} · realms: {realms}",
                s("user"),
                s("druid")
            )
        });
    let session_id: SessionId = session.session_id;
    let state = session
        .modes
        .ok_or_else(|| anyhow::anyhow!("agent advertised no Elementals"))?;
    let modes = state.available_modes;
    let mut current = state.current_mode_id.to_string();

    let agent_name = init
        .agent_info
        .map(|i| format!("{} {}", i.name, i.version))
        .unwrap_or_else(|| "agent".into());
    println!("{DIM}connected to {agent_name} · session {session_id}{RESET}");
    if let Some(acting) = acting {
        println!("{acting}");
    }
    if let Some(slug) = &opts.elemental {
        current = switch(&cx, &session_id, &modes, slug).await?;
    }
    list(&modes, &current);
    println!(
        "{DIM}/elementals · /use <slug> · /brief <text> · /quit · Ctrl-C cancels a turn{RESET}"
    );

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print_flush(&format!("\n{current}> "));
        let line = tokio::select! {
            line = lines.next_line() => line?,
            _ = tokio::signal::ctrl_c() => None,
        };
        let Some(line) = line else { break };
        let line = line.trim();
        match line
            .split_once(' ')
            .map_or((line, ""), |(c, a)| (c, a.trim()))
        {
            ("", _) => continue,
            ("/quit" | "/exit", _) => break,
            ("/elementals", _) => list(&modes, &current),
            ("/use", slug) => match switch(&cx, &session_id, &modes, slug).await {
                Ok(slug) => current = slug,
                Err(e) => println!("{e}"),
            },
            // /brief is an agent-side command: send it through as a prompt.
            (cmd, _) if cmd.starts_with('/') && cmd != "/brief" => {
                println!("unknown command {cmd}")
            }
            _ => {
                let prompt = PromptRequest::new(
                    session_id.clone(),
                    vec![ContentBlock::Text(TextContent::new(line))],
                );
                let turn = cx.send_request(prompt).block_task();
                tokio::pin!(turn);
                let response = loop {
                    tokio::select! {
                        r = &mut turn => break r?,
                        _ = tokio::signal::ctrl_c() => {
                            cx.send_notification(CancelNotification::new(session_id.clone()))?;
                        }
                    }
                };
                if response.stop_reason == StopReason::Cancelled {
                    print_flush(&format!("\n{DIM}[cancelled]{RESET}"));
                }
                println!();
            }
        }
    }
    Ok(())
}

async fn switch(
    cx: &ConnectionTo<Agent>,
    session_id: &SessionId,
    modes: &[SessionMode],
    slug: &str,
) -> anyhow::Result<String> {
    if !modes.iter().any(|m| m.id.to_string() == slug) {
        anyhow::bail!("no Elemental `{slug}`; try /elementals");
    }
    cx.send_request(SetSessionModeRequest::new(
        session_id.clone(),
        slug.to_owned(),
    ))
    .block_task()
    .await?;
    Ok(slug.to_owned())
}
