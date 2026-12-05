//! Resolving a logged-in user to the druids they may assume on this node.
//!
//! Grants come from the [`RealmStore`] (DESIGN §7.3): today `druids_core`
//! directly, later the agentdruids API with delegated tokens. Nothing here
//! depends on which.

use realm_core::{
    RealmError,
    access::{ActingMode, Principal, UserIdentity},
    model::{DruidDefinition, Slug, UserRecord},
};
use realm_store::RealmStore;

/// A druid the user may assume that reaches at least one hosted realm.
#[derive(Debug, Clone)]
pub struct EligibleDruid {
    pub druid: DruidDefinition,
    /// `druid.accessible_realms` ∩ hosted realms (never empty).
    pub realms: Vec<Slug>,
}

#[derive(Debug, Clone)]
pub struct UserAccess {
    pub user: UserRecord,
    pub druids: Vec<EligibleDruid>,
}

/// Look up the agentdruids user for `identity` and the druids they may
/// assume here.
pub async fn resolve_access(
    store: &dyn RealmStore,
    hosted: &[Slug],
    identity: &UserIdentity,
) -> Result<UserAccess, RealmError> {
    let store_err = |e: realm_store::StoreError| RealmError::Store(e.to_string());
    let who = identity.email.as_deref().unwrap_or(&identity.subject);
    let user = store
        .user_by_oidc(&identity.issuer, &identity.subject)
        .await
        .map_err(store_err)?
        .ok_or_else(|| {
            RealmError::Forbidden(format!(
                "{who} has no active agentdruids account (sign in to the druids UI once to provision it)"
            ))
        })?;
    let druids = store
        .assumable_druids(&user)
        .await
        .map_err(store_err)?
        .into_iter()
        .filter_map(|druid| {
            let realms: Vec<Slug> = druid
                .accessible_realms
                .iter()
                .filter(|r| hosted.contains(r))
                .cloned()
                .collect();
            (!realms.is_empty()).then_some(EligibleDruid { druid, realms })
        })
        .collect();
    Ok(UserAccess { user, druids })
}

impl UserAccess {
    /// Assume `slug`, or the only eligible druid when `slug` is `None`.
    pub fn assume(&self, slug: Option<&str>, mode: ActingMode) -> Result<Principal, RealmError> {
        let who = self.user.label();
        let chosen = match slug {
            Some(slug) => self
                .druids
                .iter()
                .find(|d| d.druid.slug == slug)
                .ok_or_else(|| {
                    RealmError::Forbidden(format!(
                        "{who} may not assume `{slug}` on this node (eligible: {})",
                        self.names()
                    ))
                })?,
            None => match self.druids.as_slice() {
                [only] => only,
                [] => {
                    return Err(RealmError::Forbidden(format!(
                        "{who} may not assume any druid that reaches a realm hosted on this node"
                    )));
                }
                _ => {
                    return Err(RealmError::Forbidden(format!(
                        "choose a druid to assume with --as (eligible: {})",
                        self.names()
                    )));
                }
            },
        };
        Ok(Principal {
            user: self.user.clone(),
            druid: chosen.druid.clone(),
            realms: chosen.realms.clone(),
            mode,
        })
    }

    fn names(&self) -> String {
        if self.druids.is_empty() {
            return "none".into();
        }
        self.druids
            .iter()
            .map(|d| d.druid.slug.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn druid(slug: &str, realms: &[&str]) -> DruidDefinition {
        DruidDefinition {
            id: Uuid::nil(),
            slug: slug.into(),
            name: slug.into(),
            description: None,
            status: "active".into(),
            specialization: serde_json::json!({}),
            accessible_realms: realms.iter().map(|r| r.to_string()).collect(),
            prompt_config: None,
            system_prompt: None,
            resource_access: None,
        }
    }

    fn access(druids: &[(&str, &[&str])]) -> UserAccess {
        UserAccess {
            user: UserRecord {
                id: Uuid::nil(),
                email: Some("user@druids.dev".into()),
                display_name: None,
                roles: vec!["user".into()],
            },
            druids: druids
                .iter()
                .map(|(s, r)| EligibleDruid {
                    druid: druid(s, r),
                    realms: r.iter().map(|x| x.to_string()).collect(),
                })
                .collect(),
        }
    }

    #[test]
    fn assume_picks_the_only_druid_or_requires_a_choice() {
        let one = access(&[("coordinator", &["launch-visibility"])]);
        let p = one.assume(None, ActingMode::Embodied).unwrap();
        assert_eq!(p.druid.slug, "coordinator");
        assert!(p.may_reach("launch-visibility") && !p.may_reach("ets"));

        let two = access(&[("a", &["x"]), ("b", &["y"])]);
        assert!(
            matches!(two.assume(None, ActingMode::Embodied), Err(RealmError::Forbidden(m)) if m.contains("--as"))
        );
        assert_eq!(
            two.assume(Some("b"), ActingMode::Embodied).unwrap().realms,
            ["y"]
        );
        assert!(two.assume(Some("nope"), ActingMode::Embodied).is_err());
        assert!(access(&[]).assume(None, ActingMode::Embodied).is_err());
    }
}
