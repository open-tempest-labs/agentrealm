//! The GDK (oi-kit) agent loop behind an Elemental instance.
//!
//! oi-kit supplies the state machine and operations; agentrealm supplies the
//! session plumbing (`MachineSession`, `SessionLoader`, `EffectHandler`) over an
//! in-memory conversation owned by the instance.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_agent::{
    events::AgentEvent,
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    max_turns::MaxTurnsOperation,
    operation::{Emitter, MachineEffect, Operation},
    tool::ToolOperation,
};
use oi_kit_provider_types::{
    base::Provider,
    conversation::{Conversation, message::Message, token_usage::ProviderUsage},
    model::ModelConfig,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Snapshot of the conversation handed to the state machine for one step.
pub struct Snapshot {
    id: String,
    conversation: Conversation,
}

impl MachineSession for Snapshot {
    fn id(&self) -> &str {
        &self.id
    }

    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

pub enum Effect {
    Message(Box<Message>),
    Usage(Box<ProviderUsage>),
}

impl From<Message> for Effect {
    fn from(message: Message) -> Self {
        Self::Message(Box::new(message))
    }
}

impl MachineEffect for Effect {
    fn ensure_message_ids(&mut self) {
        if let Self::Message(message) = self
            && message.id.is_none()
        {
            message.id = Some(format!("msg_{}", uuid::Uuid::now_v7()));
        }
    }
}

impl InferenceEffect for Effect {
    fn record_usage(usage: ProviderUsage) -> Self {
        Self::Usage(Box::new(usage))
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TokenTotals {
    pub input: u64,
    pub output: u64,
}

/// Owns the conversation and applies effects to it.
struct ConversationStore {
    id: String,
    conversation: Mutex<Conversation>,
    usage: Mutex<TokenTotals>,
}

#[async_trait]
impl SessionLoader<Snapshot> for ConversationStore {
    async fn load(&self, _session_id: &str) -> Result<Snapshot> {
        Ok(Snapshot {
            id: self.id.clone(),
            conversation: self.conversation.lock().unwrap().clone(),
        })
    }
}

#[async_trait]
impl EffectHandler<Snapshot, Effect> for ConversationStore {
    async fn apply_effects(&self, _: &Snapshot, effects: &mut [Effect], _: &Emitter) -> Result<()> {
        let mut conversation = self.conversation.lock().unwrap();
        let mut usage = self.usage.lock().unwrap();
        for effect in effects.iter() {
            match effect {
                Effect::Message(m) => conversation.push((**m).clone()),
                Effect::Usage(u) => {
                    let n = |v: Option<i64>| v.and_then(|v| u64::try_from(v).ok()).unwrap_or(0);
                    usage.input += n(u.usage.input_tokens);
                    usage.output += n(u.usage.output_tokens);
                }
            }
        }
        Ok(())
    }
}

/// Contributes the composed Elemental system prompt, plus this turn's extra
/// named parts, to every inference.
struct SystemPrompt {
    base: String,
    extra: Vec<(String, String)>,
}

#[async_trait]
impl Operation<Snapshot, Effect> for SystemPrompt {
    fn name(&self) -> &'static str {
        "realm_system_prompt"
    }

    async fn prompt_parts(&self, _: &Snapshot, _: &Conversation) -> Result<Vec<(String, String)>> {
        let mut parts = vec![("elemental".to_owned(), self.base.clone())];
        parts.extend(self.extra.iter().cloned());
        Ok(parts)
    }
}

pub struct AgentSpec {
    pub session_id: String,
    pub system_prompt: String,
    pub provider: Arc<dyn Provider>,
    pub model: ModelConfig,
    pub max_turns: u32,
}

/// One Elemental's agent loop and conversation. Not shared across sessions.
pub struct ElementalAgent {
    spec: AgentSpec,
    store: ConversationStore,
    /// Serializes turns: one conversation cannot run two turns at once.
    turn_lock: tokio::sync::Mutex<()>,
}

pub struct TurnResult {
    /// Assistant text produced during this turn.
    pub text: String,
    pub tool_calls: u32,
    pub tokens: TokenTotals,
}

impl ElementalAgent {
    pub fn new(spec: AgentSpec) -> Self {
        Self {
            store: ConversationStore {
                id: spec.session_id.clone(),
                conversation: Mutex::new(Conversation::new_unvalidated(Vec::<Message>::new())),
                usage: Mutex::new(TokenTotals::default()),
            },
            spec,
            turn_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Append `prompt` as a user message and run the loop until it yields.
    /// Agent events (streamed message chunks, usage) go to `events`.
    pub async fn run_turn(
        &self,
        prompt: String,
        context: Vec<(String, String)>,
        tools: Option<Arc<crate::tools::RealmTools>>,
        events: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnResult> {
        let _turn = self.turn_lock.lock().await;
        let start = {
            let mut c = self.store.conversation.lock().unwrap();
            c.push(Message::user().with_text(prompt));
            c.messages().len()
        };
        let before = *self.store.usage.lock().unwrap();

        let inference = InferenceRunner::<Snapshot, Effect>::new(
            self.spec.provider.clone(),
            self.spec.model.clone(),
        );
        // Phase 3 adds realm-bound MCP tools and realm-native tools here.
        let mut tools_op = ToolOperation::<Snapshot>::new();
        if let Some(tools) = tools {
            tools_op = tools_op.with_provider(tools);
        }
        let tools = tools_op;
        let machine = StateMachine::new(
            vec![
                Step::Operation(Arc::new(SystemPrompt {
                    base: self.spec.system_prompt.clone(),
                    extra: context,
                })),
                Step::Operation(Arc::new(tools)),
                Step::Operation(Arc::new(MaxTurnsOperation::new(self.spec.max_turns))),
                Step::Inference(Arc::new(inference)),
            ],
            cancel.clone(),
        );
        machine
            .run(
                &self.store,
                &self.spec.session_id,
                &Emitter::new(events, cancel),
            )
            .await?;

        let conversation = self.store.conversation.lock().unwrap();
        let new = conversation.messages().get(start..).unwrap_or_default();
        let text = new
            .iter()
            .filter(|m| m.role == rmcp::model::Role::Assistant && m.is_user_visible())
            .map(Message::as_concat_text)
            .collect::<Vec<_>>()
            .join("");
        let tool_calls = new
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|c| c.as_tool_request().is_some())
            .count() as u32;
        let after = *self.store.usage.lock().unwrap();
        Ok(TurnResult {
            text,
            tool_calls,
            tokens: TokenTotals {
                input: after.input - before.input,
                output: after.output - before.output,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oi_kit_provider_types::{base::MessageStream, errors::ProviderError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// First call hangs until cancelled; later calls answer "pong".
    struct HangThenAnswer(AtomicUsize);

    #[async_trait]
    impl Provider for HangThenAnswer {
        fn get_name(&self) -> &str {
            "scripted"
        }

        async fn stream(
            &self,
            _: &ModelConfig,
            _: &str,
            _: &[Message],
            _: &[rmcp::model::Tool],
        ) -> Result<MessageStream, ProviderError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(Box::pin(futures::stream::pending()));
            }
            let chunk = Ok((Some(Message::assistant().with_text("pong")), None));
            Ok(Box::pin(futures::stream::iter([chunk])))
        }
    }

    fn agent() -> ElementalAgent {
        ElementalAgent::new(AgentSpec {
            session_id: "test".into(),
            system_prompt: "test".into(),
            provider: Arc::new(HangThenAnswer(AtomicUsize::new(0))),
            model: ModelConfig::new("test"),
            max_turns: 4,
        })
    }

    #[tokio::test]
    async fn cancelled_turn_leaves_the_conversation_usable() {
        let agent = agent();
        let (tx, _rx) = mpsc::unbounded_channel();

        let turn = CancellationToken::new();
        let canceller = turn.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            agent.run_turn("ping".into(), vec![], None, tx.clone(), turn.clone()),
        )
        .await
        .expect("cancellation should end the hung turn")
        .unwrap();
        assert!(turn.is_cancelled());
        assert_eq!(first.text, "");

        let second = agent
            .run_turn(
                "ping again".into(),
                vec![],
                None,
                tx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(second.text, "pong");
    }
}
