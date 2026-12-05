//! In-memory snapshot of the hosted realms and their Elemental definitions,
//! periodically refreshed from the agentdruids database.

use std::{collections::HashMap, sync::Arc};

use realm_core::{
    RealmError,
    model::{ElementalDefinition, ModelBinding, Realm},
};
use realm_store::RealmStore;
use tokio::sync::RwLock;

#[derive(Debug, Clone)]
pub struct HostedRealm {
    pub realm: Realm,
    pub elementals: HashMap<String, ElementalDefinition>,
}

/// A resolved Elemental ready to be instantiated for a session.
#[derive(Debug, Clone)]
pub struct ResolvedElemental {
    pub realm: Realm,
    pub definition: ElementalDefinition,
    pub model: ModelBinding,
}

pub struct RealmCatalog {
    store: Arc<dyn RealmStore>,
    realm_slugs: Vec<String>,
    realms: RwLock<HashMap<String, HostedRealm>>,
}

impl RealmCatalog {
    pub fn new(store: Arc<dyn RealmStore>, realm_slugs: Vec<String>) -> Self {
        Self {
            store,
            realm_slugs,
            realms: RwLock::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &Arc<dyn RealmStore> {
        &self.store
    }

    /// Realm slugs this node is configured to host.
    pub fn realm_slugs(&self) -> &[String] {
        &self.realm_slugs
    }

    /// Elementals bound to any of `realms`, as `(realm slug, definition)`,
    /// sorted by Elemental slug.
    pub async fn elementals_in(&self, realms: &[String]) -> Vec<(String, ElementalDefinition)> {
        let mut out: Vec<_> = self
            .realms
            .read()
            .await
            .values()
            .filter(|h| realms.contains(&h.realm.slug))
            .flat_map(|h| {
                h.elementals
                    .values()
                    .map(|e| (h.realm.slug.clone(), e.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        out.sort_by(|a, b| a.1.slug.cmp(&b.1.slug));
        out
    }

    /// Reload every hosted realm. Sessions already running keep the definitions
    /// they were instantiated with.
    pub async fn refresh(&self) -> Result<(), RealmError> {
        let mut next = HashMap::new();
        for slug in &self.realm_slugs {
            let store_err = |e: realm_store::StoreError| RealmError::Store(e.to_string());
            let realm = self
                .store
                .realm(slug)
                .await
                .map_err(store_err)?
                .ok_or_else(|| RealmError::RealmNotHosted(slug.clone()))?;
            let elementals = self
                .store
                .elementals_for_realm(slug)
                .await
                .map_err(store_err)?
                .into_iter()
                .map(|e| (e.slug.clone(), e))
                .collect();
            next.insert(slug.clone(), HostedRealm { realm, elementals });
        }
        *self.realms.write().await = next;
        Ok(())
    }

    pub async fn hosted(&self) -> Vec<HostedRealm> {
        self.realms.read().await.values().cloned().collect()
    }

    /// Find an Elemental by slug across hosted realms and resolve its model binding.
    pub async fn resolve(&self, elemental: &str) -> Result<ResolvedElemental, RealmError> {
        let (realm, definition) = {
            let realms = self.realms.read().await;
            realms
                .values()
                .find_map(|h| {
                    h.elementals
                        .get(elemental)
                        .map(|d| (h.realm.clone(), d.clone()))
                })
                .ok_or_else(|| RealmError::ElementalNotFound(elemental.to_owned()))?
        };
        let named = match definition.llm_config.model_config_id.as_deref() {
            Some(id) => self
                .store
                .model_configuration(id)
                .await
                .map_err(|e| RealmError::Store(e.to_string()))?,
            None => None,
        };
        let model = ModelBinding::resolve(&definition.llm_config, named.as_ref())
            .ok_or_else(|| RealmError::NoModelBinding(elemental.to_owned()))?;
        Ok(ResolvedElemental {
            realm,
            definition,
            model,
        })
    }
}
