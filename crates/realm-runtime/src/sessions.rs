//! Concurrent realm sessions, each owning its own Elemental instances.

use std::{collections::HashMap, sync::Arc};

use realm_core::{
    RealmError,
    access::Principal,
    session::{ActivityRequest, RealmSessionId, SessionOrigin},
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    RuntimeSettings,
    catalog::RealmCatalog,
    gdk_agent::events::AgentEvent,
    instance::{ElementalInstance, TurnOutput},
    prompt::{self, Contribution},
    tools::{Approver, RealmTools},
};

pub struct RealmSession {
    pub id: RealmSessionId,
    pub origin: SessionOrigin,
    /// Who is acting, as which druid, reaching which realms (DESIGN §7).
    pub principal: Principal,
    cancel: CancellationToken,
    settings: Arc<RuntimeSettings>,
    /// Lazily instantiated per Elemental slug, never shared across sessions.
    instances: Mutex<HashMap<String, Arc<ElementalInstance>>>,
    /// The session brief: the druids-UI session prompt equivalent.
    brief: std::sync::Mutex<Option<String>>,
    /// Latest output per Elemental, shared with the others as context.
    contributions: std::sync::Mutex<Vec<Contribution>>,
}

impl RealmSession {
    /// Get this session's instance of `elemental`, creating it on first use.
    /// Fails unless the Elemental's realm is within the principal's reach.
    pub async fn elemental(
        &self,
        catalog: &RealmCatalog,
        elemental: &str,
    ) -> Result<Arc<ElementalInstance>, RealmError> {
        let mut instances = self.instances.lock().await;
        if let Some(i) = instances.get(elemental) {
            return Ok(i.clone());
        }
        let resolved = catalog.resolve(elemental).await?;
        if !self.principal.may_reach(&resolved.realm.slug) {
            return Err(RealmError::Forbidden(format!(
                "druid `{}` does not reach realm `{}` (Elemental `{elemental}`)",
                self.principal.druid.slug, resolved.realm.slug
            )));
        }
        let inst = Arc::new(ElementalInstance::new(
            resolved,
            &self.settings,
            self.id.to_string(),
            &self.cancel,
        )?);
        instances.insert(elemental.to_owned(), inst.clone());
        Ok(inst)
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn set_brief(&self, brief: Option<String>) {
        *self.brief.lock().unwrap() = brief.filter(|b| !b.trim().is_empty());
    }

    pub fn brief(&self) -> Option<String> {
        self.brief.lock().unwrap().clone()
    }

    /// Run one turn of `elemental` with the session's directing context (the
    /// assumed druid, the brief, other Elementals' contributions), then record
    /// its output as this Elemental's contribution.
    pub async fn run_turn(
        &self,
        catalog: &RealmCatalog,
        elemental: &str,
        request: &ActivityRequest,
        approver: Arc<dyn Approver>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<TurnOutput, RealmError> {
        let instance = self.elemental(catalog, elemental).await?;
        // Native tools for this turn: the Elemental's grants ∩ the assumed
        // druid's (docs/permissions.md §5), resolved on this node's mounts.
        let grants = |ra: Option<&realm_core::model::ResourceAccess>| {
            ra.map(|r| r.grants()).unwrap_or_default()
        };
        let tools = Arc::new(RealmTools::new(
            grants(instance.resolved().definition.resource_access.as_ref()),
            Some(grants(self.principal.druid.resource_access.as_ref())),
            self.settings.files.clone(),
            approver,
        ));
        let others: Vec<Contribution> = self
            .contributions
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.elemental != elemental)
            .cloned()
            .collect();
        let context = prompt::directing_context(&self.principal, self.brief().as_deref(), &others);
        let output = instance
            .run_turn(request, context, Some(tools), events)
            .await?;
        if !output.cancelled && !output.content.trim().is_empty() {
            let mut contributions = self.contributions.lock().unwrap();
            contributions.retain(|c| c.elemental != elemental);
            contributions.push(Contribution {
                elemental: elemental.to_owned(),
                text: output.content.clone(),
            });
        }
        Ok(output)
    }
}

pub struct SessionRegistry {
    settings: Arc<RuntimeSettings>,
    max_sessions: usize,
    root_cancel: CancellationToken,
    sessions: RwLock<HashMap<RealmSessionId, Arc<RealmSession>>>,
}

impl SessionRegistry {
    pub fn new(
        settings: RuntimeSettings,
        max_sessions: usize,
        root_cancel: CancellationToken,
    ) -> Self {
        Self {
            settings: Arc::new(settings),
            max_sessions,
            root_cancel,
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub async fn open(
        &self,
        origin: SessionOrigin,
        principal: Principal,
    ) -> Result<Arc<RealmSession>, RealmError> {
        let mut sessions = self.sessions.write().await;
        if sessions.len() >= self.max_sessions {
            return Err(RealmError::CapacityExceeded(self.max_sessions));
        }
        let session = Arc::new(RealmSession {
            id: RealmSessionId::new(),
            origin,
            principal,
            cancel: self.root_cancel.child_token(),
            settings: self.settings.clone(),
            instances: Mutex::new(HashMap::new()),
            brief: std::sync::Mutex::new(None),
            contributions: std::sync::Mutex::new(Vec::new()),
        });
        sessions.insert(session.id, session.clone());
        Ok(session)
    }

    pub async fn get(&self, id: RealmSessionId) -> Option<Arc<RealmSession>> {
        self.sessions.read().await.get(&id).cloned()
    }

    /// Cancel and drop a session; its Elemental instances go with it.
    pub async fn close(&self, id: RealmSessionId) -> bool {
        match self.sessions.write().await.remove(&id) {
            Some(s) => {
                s.cancel();
                true
            }
            None => false,
        }
    }

    pub async fn len(&self) -> usize {
        self.sessions.read().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use realm_core::model::*;
    use realm_store::{RealmStore, Result};
    use uuid::Uuid;

    struct FakeStore;

    fn test_settings() -> RuntimeSettings {
        RuntimeSettings::from_config(&realm_core::RealmConfig::default())
    }

    /// A user acting as a druid that reaches only `realms`.
    fn principal(realms: &[&str]) -> Principal {
        Principal {
            user: UserRecord {
                id: Uuid::nil(),
                email: Some("user@druids.dev".into()),
                display_name: None,
                roles: vec!["user".into()],
            },
            druid: DruidDefinition {
                id: Uuid::nil(),
                slug: "coordinator".into(),
                name: "Coordinator".into(),
                description: None,
                status: "active".into(),
                specialization: serde_json::json!({}),
                accessible_realms: realms.iter().map(|r| r.to_string()).collect(),
                prompt_config: None,
                system_prompt: None,
                resource_access: None,
            },
            realms: realms.iter().map(|r| r.to_string()).collect(),
            mode: realm_core::access::ActingMode::Embodied,
        }
    }

    #[async_trait]
    impl RealmStore for FakeStore {
        async fn realm(&self, slug: &str) -> Result<Option<Realm>> {
            Ok(Some(Realm {
                id: Uuid::nil(),
                slug: slug.into(),
                name: slug.into(),
                description: None,
                realm_type: "collaborative".into(),
                status: "active".into(),
                configuration: serde_json::json!({}),
                prompt_layer: None,
                mcp_servers: vec![],
            }))
        }
        async fn elementals_for_realm(&self, realm: &str) -> Result<Vec<ElementalDefinition>> {
            Ok(vec![ElementalDefinition {
                id: Uuid::nil(),
                slug: format!("{realm}-elemental"),
                name: realm.into(),
                description: None,
                status: "active".into(),
                capabilities: serde_json::json!([]),
                specialization: serde_json::json!({}),
                personality: serde_json::json!({}),
                mcp_tools: vec![],
                tool_permissions: serde_json::json!({}),
                llm_config: LlmConfig {
                    provider: Some("ollama".into()),
                    model: Some("llama3.1".into()),
                    ..Default::default()
                },
                realm_access: RealmAccess {
                    bound_realm_id: Some(realm.into()),
                    current_realm_id: None,
                },
                prompt_config: None,
                resource_access: None,
                version: 1,
            }])
        }
        async fn model_configuration(&self, _id: &str) -> Result<Option<ModelConfiguration>> {
            Ok(None)
        }
        async fn user_by_oidc(&self, _: &str, _: &str) -> Result<Option<UserRecord>> {
            Ok(None)
        }
        async fn assumable_druids(&self, _: &UserRecord) -> Result<Vec<DruidDefinition>> {
            Ok(vec![])
        }
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn sessions_get_isolated_instances() {
        let catalog = RealmCatalog::new(Arc::new(FakeStore), vec!["geo".into()]);
        catalog.refresh().await.unwrap();
        let reg = SessionRegistry::new(test_settings(), 4, CancellationToken::new());

        let a = reg
            .open(SessionOrigin::Local, principal(&["geo"]))
            .await
            .unwrap();
        let b = reg
            .open(SessionOrigin::Local, principal(&["geo"]))
            .await
            .unwrap();
        let a1 = a.elemental(&catalog, "geo-elemental").await.unwrap();
        let a2 = a.elemental(&catalog, "geo-elemental").await.unwrap();
        let b1 = b.elemental(&catalog, "geo-elemental").await.unwrap();

        assert!(Arc::ptr_eq(&a1, &a2), "same session reuses its instance");
        assert!(!Arc::ptr_eq(&a1, &b1), "sessions never share instances");

        assert!(reg.close(a.id).await);
        assert!(a.cancel.is_cancelled());
        assert!(!b.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn capacity_is_enforced() {
        let reg = SessionRegistry::new(test_settings(), 1, CancellationToken::new());
        reg.open(SessionOrigin::Local, principal(&["geo"]))
            .await
            .unwrap();
        assert!(matches!(
            reg.open(SessionOrigin::Local, principal(&["geo"])).await,
            Err(RealmError::CapacityExceeded(1))
        ));
    }

    #[tokio::test]
    async fn elementals_outside_the_druids_realms_are_refused() {
        let catalog = RealmCatalog::new(Arc::new(FakeStore), vec!["geo".into(), "sea".into()]);
        catalog.refresh().await.unwrap();
        let reg = SessionRegistry::new(test_settings(), 4, CancellationToken::new());
        let session = reg
            .open(SessionOrigin::Local, principal(&["geo"]))
            .await
            .unwrap();

        assert!(session.elemental(&catalog, "geo-elemental").await.is_ok());
        assert!(matches!(
            session.elemental(&catalog, "sea-elemental").await,
            Err(RealmError::Forbidden(m)) if m.contains("does not reach realm `sea`")
        ));
    }
}
