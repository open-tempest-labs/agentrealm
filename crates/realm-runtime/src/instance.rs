//! A session-scoped instance of an Elemental.

use realm_core::{RealmError, session::ActivityRequest};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    RuntimeSettings,
    agent::{AgentSpec, ElementalAgent},
    catalog::ResolvedElemental,
    gdk_agent::events::AgentEvent,
    provider,
};

#[derive(Debug, Clone, Serialize)]
pub struct TurnOutput {
    pub content: String,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The turn was stopped by [`ElementalInstance::cancel_turn`] or session close.
    pub cancelled: bool,
}

/// One Elemental, instantiated for exactly one session: its own GDK agent loop,
/// conversation and cancellation scope.
pub struct ElementalInstance {
    resolved: ResolvedElemental,
    agent: ElementalAgent,
    /// Instance lifetime; cancelled when the session closes.
    cancel: CancellationToken,
    /// The in-flight turn, if any. Cancelling it leaves later turns usable.
    current_turn: std::sync::Mutex<Option<CancellationToken>>,
}

impl ElementalInstance {
    pub fn new(
        resolved: ResolvedElemental,
        settings: &RuntimeSettings,
        session_id: String,
        parent_cancel: &CancellationToken,
    ) -> Result<Self, RealmError> {
        let def = &resolved.definition;
        let provider = provider::build_provider(&resolved.model, settings)
            .map_err(|e| RealmError::Provider(format!("{}: {e:#}", def.slug)))?;
        let max_turns = def
            .llm_config
            .agentic_loop
            .as_ref()
            .filter(|l| l.enabled)
            .and_then(|l| l.max_iterations)
            .unwrap_or(settings.default_max_turns);
        let agent = ElementalAgent::new(AgentSpec {
            session_id,
            system_prompt: settings.prompts.compose(&resolved),
            model: provider::model_config(&resolved.model),
            provider,
            max_turns,
        });
        Ok(Self {
            resolved,
            agent,
            cancel: parent_cancel.child_token(),
            current_turn: std::sync::Mutex::new(None),
        })
    }

    pub fn slug(&self) -> &str {
        &self.resolved.definition.slug
    }

    pub fn resolved(&self) -> &ResolvedElemental {
        &self.resolved
    }

    /// Cancel the instance for good (session teardown).
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Cancel only the in-flight turn, if any.
    pub fn cancel_turn(&self) {
        if let Some(turn) = self.current_turn.lock().unwrap().as_ref() {
            turn.cancel();
        }
    }

    /// Run one activity turn through the GDK agentic loop. Streaming agent
    /// events are forwarded to `events`.
    /// `context` adds named system-prompt parts for this turn only (the
    /// session's directing context, DESIGN §7.2).
    pub async fn run_turn(
        &self,
        request: &ActivityRequest,
        context: Vec<(String, String)>,
        tools: Option<std::sync::Arc<crate::tools::RealmTools>>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<TurnOutput, RealmError> {
        let turn = self.cancel.child_token();
        *self.current_turn.lock().unwrap() = Some(turn.clone());
        let result = self
            .agent
            .run_turn(
                activity_prompt(request),
                context,
                tools,
                events,
                turn.clone(),
            )
            .await;
        *self.current_turn.lock().unwrap() = None;
        let result = result.map_err(|e| RealmError::Agent(format!("{e:#}")))?;
        Ok(TurnOutput {
            content: result.text,
            tool_calls: result.tool_calls,
            input_tokens: result.tokens.input,
            output_tokens: result.tokens.output,
            cancelled: turn.is_cancelled(),
        })
    }
}

/// Render an engine activity as the user message for the Elemental.
fn activity_prompt(request: &ActivityRequest) -> String {
    let mut prompt = request.task_description.clone();
    let non_empty = |v: &Value| !(v.is_null() || v.as_object().is_some_and(|o| o.is_empty()));
    if non_empty(&request.parameters) {
        prompt.push_str("\n\n## Parameters\n```json\n");
        prompt.push_str(&serde_json::to_string_pretty(&request.parameters).unwrap_or_default());
        prompt.push_str("\n```");
    }
    if non_empty(&request.context.previous_outputs) {
        prompt.push_str("\n\n## Outputs from previous workflow steps\n```json\n");
        prompt.push_str(
            &serde_json::to_string_pretty(&request.context.previous_outputs).unwrap_or_default(),
        );
        prompt.push_str("\n```");
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_prompt_includes_context_only_when_present() {
        let mut req = ActivityRequest {
            elemental: "e".into(),
            task_description: "Summarize".into(),
            parameters: Value::Null,
            context: Default::default(),
        };
        assert_eq!(activity_prompt(&req), "Summarize");
        req.context.previous_outputs = serde_json::json!({"step1": "facts"});
        assert!(activity_prompt(&req).contains("previous workflow steps"));
        assert!(!activity_prompt(&req).contains("## Parameters"));
    }
}
