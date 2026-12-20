//! ACP agent side: serves the realm to a local ACP client over stdio.
//!
//! Access follows DESIGN §7: the user logs in (device code, `agentrealm
//! login`) and *assumes a druid* for the session, acting as it (embodied mode).
//!
//! | ACP | Realm |
//! |---|---|
//! | `initialize` | advertises the terminal login method (`agentrealm login`) |
//! | `session/new` | resolve the logged-in user, assume a druid (`_meta.agentrealm.druid`, `acp --as`, or the only eligible one), open a [`RealmSession`] |
//! | session modes | the Elementals in the druid's reachable realms |
//! | `session/set_mode` | switch the addressed Elemental (each keeps its own conversation) |
//! | `session/prompt` | `/brief …` sets the session brief; otherwise one Elemental turn with the druid's directing context |
//! | `session/cancel` | cancel the in-flight turn |

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use agent_client_protocol::{
    Agent, Client, ConnectionTo, Error, Responder, Result, Stdio,
    schema::v1::{
        AgentCapabilities, AuthMethod, AuthMethodTerminal, AuthenticateRequest,
        AuthenticateResponse, AvailableCommand, AvailableCommandsUpdate, CancelNotification,
        Content, ContentBlock, ContentChunk, Implementation, InitializeRequest, InitializeResponse,
        NewSessionRequest, NewSessionResponse, PermissionOption, PermissionOptionKind,
        PromptRequest, PromptResponse, RequestPermissionOutcome, RequestPermissionRequest,
        SessionId, SessionMode, SessionModeState, SessionNotification, SessionUpdate,
        SetSessionModeRequest, SetSessionModeResponse, StopReason, TextContent, ToolCall,
        ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    },
};
use realm_auth::{AuthError, CredentialStore, OidcClient};
use realm_core::{
    RealmError,
    access::{ActingMode, Principal},
    session::{ActivityRequest, SessionOrigin},
};
use realm_runtime::{
    RealmCatalog, RealmSession, SessionRegistry,
    gdk_agent::events::AgentEvent,
    gdk_providers::conversation::message::MessageContent,
    resolve_access,
    tools::{ApprovalRequest, Approver},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// Asks the ACP client to approve a tool call (`session/request_permission`).
struct AcpApprover {
    cx: ConnectionTo<Client>,
    session_id: SessionId,
}

#[async_trait::async_trait]
impl Approver for AcpApprover {
    async fn approve(&self, request: &ApprovalRequest) -> bool {
        let mut fields = ToolCallUpdateFields::new()
            .title(request.summary.clone())
            .kind(tool_kind(&request.tool));
        fields.raw_input = Some(request.input.clone());
        let ask = RequestPermissionRequest::new(
            self.session_id.clone(),
            ToolCallUpdate::new(request.tool_call_id.clone(), fields),
            vec![
                PermissionOption::new("allow", "Allow", PermissionOptionKind::AllowOnce),
                PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            ],
        );
        match self.cx.send_request(ask).block_task().await {
            Ok(resp) => matches!(
                resp.outcome,
                RequestPermissionOutcome::Selected(ref s) if s.option_id.to_string() == "allow"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "permission request failed; denying");
                false
            }
        }
    }
}

fn tool_kind(tool: &str) -> ToolKind {
    match tool {
        "read_file" | "list_files" => ToolKind::Read,
        "write_file" => ToolKind::Edit,
        "fetch_url" => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

/// The terminal login method advertised to ACP clients.
pub const LOGIN_METHOD: &str = "device-code";

/// Shared state behind every ACP handler.
pub struct AcpRealm {
    catalog: Arc<RealmCatalog>,
    sessions: Arc<SessionRegistry>,
    oidc: OidcClient,
    credentials: CredentialStore,
    /// Druid to assume when the client doesn't name one (`acp --as`).
    default_druid: Option<String>,
    active: Mutex<HashMap<String, AcpSession>>,
}

struct AcpSession {
    realm: Arc<RealmSession>,
    elemental: String,
}

impl AcpRealm {
    pub fn new(
        catalog: Arc<RealmCatalog>,
        sessions: Arc<SessionRegistry>,
        oidc: OidcClient,
        credentials: CredentialStore,
        default_druid: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            catalog,
            sessions,
            oidc,
            credentials,
            default_druid,
            active: Mutex::new(HashMap::new()),
        })
    }

    /// The logged-in user acting as the requested (or only eligible) druid.
    async fn principal(&self, druid: Option<&str>) -> Result<Principal> {
        let identity = self
            .oidc
            .current_identity(&self.credentials)
            .await
            .map_err(auth_error)?;
        let access = resolve_access(
            self.catalog.store().as_ref(),
            self.catalog.realm_slugs(),
            &identity,
        )
        .await
        .map_err(realm_error)?;
        let druid = druid.or(self.default_druid.as_deref());
        access
            .assume(druid, ActingMode::Embodied)
            .map_err(realm_error)
    }

    fn session(&self, id: &SessionId) -> Result<(Arc<RealmSession>, String)> {
        let active = self.active.lock().unwrap();
        let s = active
            .get(&id.to_string())
            .ok_or_else(|| invalid_params(format!("unknown session {id}")))?;
        Ok((s.realm.clone(), s.elemental.clone()))
    }

    async fn new_session(&self, req: &NewSessionRequest) -> Result<NewSessionResponse> {
        let requested = req
            .meta
            .as_ref()
            .and_then(|m| m.get("agentrealm"))
            .and_then(|a| a.get("druid"))
            .and_then(Value::as_str);
        let principal = self.principal(requested).await?;

        let mut modes: Vec<SessionMode> = self
            .catalog
            .elementals_in(&principal.realms)
            .await
            .into_iter()
            .map(|(realm, e)| {
                SessionMode::new(e.slug.clone(), format!("{} ({realm})", e.name))
                    .description(e.description.clone())
            })
            .collect();
        modes.sort_by_key(|m| m.id.to_string());
        let first = modes
            .first()
            .ok_or_else(|| {
                invalid_params(format!(
                    "druid `{}` reaches no active Elementals on this node",
                    principal.druid.slug
                ))
            })?
            .id
            .clone();

        let meta = json!({ "agentrealm": {
            "user": principal.user.label(),
            "druid": principal.druid.slug,
            "druidName": principal.druid.name,
            "realms": principal.realms,
            "mode": "embodied",
        }});
        tracing::info!(principal = %principal.label(), realms = ?principal.realms, "ACP session opened");
        let realm = self
            .sessions
            .open(SessionOrigin::Local, principal)
            .await
            .map_err(realm_error)?;
        let id = realm.id.to_string();
        self.active.lock().unwrap().insert(
            id.clone(),
            AcpSession {
                realm,
                elemental: first.to_string(),
            },
        );
        let mut response = NewSessionResponse::new(id).modes(SessionModeState::new(first, modes));
        response.meta = meta.as_object().cloned();
        Ok(response)
    }

    fn set_mode(&self, req: &SetSessionModeRequest) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        let s = active
            .get_mut(&req.session_id.to_string())
            .ok_or_else(|| invalid_params(format!("unknown session {}", req.session_id)))?;
        s.elemental = req.mode_id.to_string();
        Ok(())
    }

    async fn cancel(&self, id: &SessionId) {
        let Ok((realm, elemental)) = self.session(id) else {
            return;
        };
        if let Ok(instance) = realm.elemental(&self.catalog, &elemental).await {
            instance.cancel_turn();
        }
    }

    async fn prompt(&self, req: PromptRequest, cx: ConnectionTo<Client>) -> Result<PromptResponse> {
        let (realm, elemental) = self.session(&req.session_id)?;
        let text = prompt_text(&req.prompt);

        if let Some(rest) = text.trim_start().strip_prefix("/brief") {
            let reply = match rest.trim() {
                "" => match realm.brief() {
                    Some(b) => format!("Current session brief:\n{b}"),
                    None => "No session brief set. Use /brief <text>.".to_owned(),
                },
                brief => {
                    realm.set_brief(Some(brief.to_owned()));
                    "Session brief set; every Elemental in this session will receive it.".to_owned()
                }
            };
            cx.send_notification(SessionNotification::new(
                req.session_id.clone(),
                SessionUpdate::AgentMessageChunk(text_chunk(&reply)),
            ))?;
            return Ok(PromptResponse::new(StopReason::EndTurn));
        }

        let (tx, mut rx) = mpsc::unbounded_channel();
        let session_id = req.session_id.clone();
        let forward_cx = cx.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                for update in updates(event) {
                    let n = SessionNotification::new(session_id.clone(), update);
                    if forward_cx.send_notification(n).is_err() {
                        return;
                    }
                }
            }
        });

        let request = ActivityRequest {
            elemental: elemental.clone(),
            task_description: text,
            parameters: Value::Null,
            context: Default::default(),
        };
        let approver: Arc<dyn Approver> = Arc::new(AcpApprover {
            cx: cx.clone(),
            session_id: req.session_id.clone(),
        });
        let result = realm
            .run_turn(&self.catalog, &elemental, &request, approver, tx)
            .await;
        let _ = forwarder.await;
        let output = result.map_err(realm_error)?;
        Ok(PromptResponse::new(if output.cancelled {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        }))
    }
}

fn text_chunk(text: &str) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

/// Map a GDK agent event onto ACP session updates (streamed assistant chunks).
fn updates(event: AgentEvent) -> Vec<SessionUpdate> {
    let AgentEvent::Message(message) = event else {
        return Vec::new();
    };
    if !message.is_user_visible() {
        return Vec::new();
    }
    message
        .content
        .iter()
        .filter_map(|c| match c {
            MessageContent::Text(_) => c
                .as_text()
                .filter(|t| !t.is_empty())
                .map(|t| SessionUpdate::AgentMessageChunk(text_chunk(t))),
            MessageContent::Thinking(t) if !t.thinking.is_empty() => {
                Some(SessionUpdate::AgentThoughtChunk(text_chunk(&t.thinking)))
            }
            MessageContent::ToolRequest(req) => {
                let (name, title, input) = match &req.tool_call {
                    Ok(call) => {
                        let args = call.arguments.clone().map(serde_json::Value::Object);
                        let target = args
                            .as_ref()
                            .and_then(|a| {
                                ["file_url", "directory_url", "url"]
                                    .iter()
                                    .find_map(|k| a.get(*k)?.as_str())
                            })
                            .map(|t| format!(" {t}"))
                            .unwrap_or_default();
                        (
                            call.name.to_string(),
                            format!("{}{target}", call.name),
                            args,
                        )
                    }
                    Err(e) => (
                        "invalid".to_owned(),
                        format!("invalid tool call: {}", e.message),
                        None,
                    ),
                };
                let mut tc = ToolCall::new(req.id.clone(), title)
                    .kind(tool_kind(&name))
                    .status(ToolCallStatus::InProgress);
                tc.raw_input = input;
                Some(SessionUpdate::ToolCall(tc))
            }
            MessageContent::ToolResponse(resp) => {
                let (failed, output) = match &resp.tool_result {
                    Ok(r) => (
                        r.is_error == Some(true),
                        r.content
                            .iter()
                            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    Err(e) => (true, e.message.to_string()),
                };
                let output: String = output.chars().take(2000).collect();
                let fields = ToolCallUpdateFields::new()
                    .status(if failed {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Completed
                    })
                    .content(vec![ToolCallContent::Content(Content::new(
                        ContentBlock::Text(TextContent::new(output)),
                    ))]);
                Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    resp.id.clone(),
                    fields,
                )))
            }
            _ => None,
        })
        .collect()
}

fn prompt_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn invalid_params(message: impl ToString) -> Error {
    Error::invalid_params().data(message.to_string())
}

fn internal(message: impl ToString) -> Error {
    Error::internal_error().data(message.to_string())
}

fn auth_error(e: AuthError) -> Error {
    match e {
        AuthError::NotLoggedIn | AuthError::Expired => Error::auth_required().data(e.to_string()),
        other => internal(other),
    }
}

fn realm_error(e: RealmError) -> Error {
    match e {
        RealmError::AuthRequired(m) => Error::auth_required().data(m),
        RealmError::Forbidden(m) => Error::invalid_request().data(format!("forbidden: {m}")),
        other => internal(other),
    }
}

/// Serve ACP on stdin/stdout until the client disconnects.
pub async fn serve_stdio(realm: Arc<AcpRealm>) -> Result<()> {
    Agent
        .builder()
        .name("agentrealm")
        .on_receive_request(
            async move |init: InitializeRequest, responder: Responder<InitializeResponse>, _cx| {
                let login = AuthMethodTerminal::new(LOGIN_METHOD, "Log in with a device code")
                    .description("Runs `agentrealm login`: open the shown URL, enter the code.")
                    .args(vec!["login".to_owned()]);
                responder.respond(
                    InitializeResponse::new(init.protocol_version)
                        .agent_capabilities(AgentCapabilities::new())
                        .auth_methods(vec![AuthMethod::Terminal(login)])
                        .agent_info(Implementation::new("agentrealm", env!("CARGO_PKG_VERSION"))),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let realm = realm.clone();
                // Terminal login happens out of band; this just reports whether
                // a valid login is now cached.
                async move |_req: AuthenticateRequest,
                            responder: Responder<AuthenticateResponse>,
                            _cx| {
                    match realm.oidc.current_identity(&realm.credentials).await {
                        Ok(_) => responder.respond(AuthenticateResponse::new()),
                        Err(e) => responder.respond_with_error(auth_error(e)),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let realm = realm.clone();
                async move |req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    match realm.new_session(&req).await {
                        Ok(resp) => {
                            let session_id = resp.session_id.clone();
                            responder.respond(resp)?;
                            let brief = AvailableCommand::new(
                                "brief",
                                "Set the session brief every Elemental receives (no text: show it)",
                            );
                            cx.send_notification(SessionNotification::new(
                                session_id,
                                SessionUpdate::AvailableCommandsUpdate(
                                    AvailableCommandsUpdate::new(vec![brief]),
                                ),
                            ))
                        }
                        Err(e) => responder.respond_with_error(e),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let realm = realm.clone();
                async move |req: SetSessionModeRequest,
                            responder: Responder<SetSessionModeResponse>,
                            _cx| {
                    match realm.set_mode(&req) {
                        Ok(()) => responder.respond(SetSessionModeResponse::new()),
                        Err(e) => responder.respond_with_error(e),
                    }
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let realm = realm.clone();
                async move |req: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    // Run the turn off the dispatch loop so `session/cancel`
                    // and other sessions' traffic keep flowing.
                    let realm = realm.clone();
                    let turn_cx = cx.clone();
                    cx.spawn(async move {
                        match realm.prompt(req, turn_cx).await {
                            Ok(resp) => responder.respond(resp),
                            Err(e) => responder.respond_with_error(e),
                        }
                    })
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let realm = realm.clone();
                async move |n: CancelNotification, _cx: ConnectionTo<Client>| {
                    realm.cancel(&n.session_id).await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await
}
