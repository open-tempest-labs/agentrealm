//! Read-only access to the agentdruids database, the source of truth for realm
//! metadata, realm-bound Elementals, model configurations and tool access.
//!
//! agentrealm never migrates or writes `druids_core`; schema ownership stays
//! with agentdruids (`src/database/migrations`). Queries are runtime-checked so
//! the build does not need a live database.

use async_trait::async_trait;
use realm_core::model::{
    DruidDefinition, ElementalDefinition, LlmConfig, ModelConfiguration, PromptConfig, Realm,
    RealmAccess, ResourceAccess, UserRecord, accessible_realms,
};
use serde_json::Value;
use sqlx::{PgPool, Row, postgres::PgPoolOptions, postgres::PgRow};

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("malformed `{column}` JSON on {entity}: {source}")]
    Json {
        entity: String,
        column: &'static str,
        source: serde_json::Error,
    },
}

/// Abstraction over the source of truth so the runtime can be tested without Postgres.
#[async_trait]
pub trait RealmStore: Send + Sync {
    async fn realm(&self, slug: &str) -> Result<Option<Realm>>;
    async fn elementals_for_realm(&self, realm_slug: &str) -> Result<Vec<ElementalDefinition>>;
    async fn model_configuration(&self, id: &str) -> Result<Option<ModelConfiguration>>;

    /// The active agentdruids user for an OIDC identity, with roles.
    async fn user_by_oidc(&self, issuer: &str, subject: &str) -> Result<Option<UserRecord>>;

    /// Active druids `user` may assume: direct grants, grants to the user's
    /// groups, or every druid for admins (agentdruids' assume-gate rules).
    async fn assumable_druids(&self, user: &UserRecord) -> Result<Vec<DruidDefinition>>;

    async fn ping(&self) -> Result<()>;
}

pub struct PgRealmStore {
    pool: PgPool,
}

impl PgRealmStore {
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect_lazy(url)?;
        Ok(Self { pool })
    }
}

fn json<T: serde::de::DeserializeOwned + Default>(
    row: &PgRow,
    column: &'static str,
    entity: &str,
) -> Result<T> {
    match row.try_get::<Option<Value>, _>(column)? {
        None | Some(Value::Null) => Ok(T::default()),
        Some(v) => serde_json::from_value(v).map_err(|source| StoreError::Json {
            entity: entity.to_owned(),
            column,
            source,
        }),
    }
}

fn realm_from_row(row: &PgRow) -> Result<Realm> {
    let slug: String = row.try_get("slug_id")?;
    let configuration: Value = json(row, "configuration", &slug)?;
    let prompt_layer = configuration
        .get("promptLayer")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(Realm {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        realm_type: row.try_get("type")?,
        status: row.try_get("status")?,
        mcp_servers: json(row, "mcp_servers", &slug)?,
        configuration,
        prompt_layer,
        slug,
    })
}

fn elemental_from_row(row: &PgRow) -> Result<ElementalDefinition> {
    let slug: String = row.try_get("slug_id")?;
    Ok(ElementalDefinition {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        status: row.try_get("status")?,
        capabilities: json(row, "capabilities", &slug)?,
        specialization: json(row, "specialization", &slug)?,
        personality: json(row, "personality", &slug)?,
        mcp_tools: json(row, "mcp_tools", &slug)?,
        tool_permissions: json(row, "tool_permissions", &slug)?,
        llm_config: json::<LlmConfig>(row, "llm_config", &slug)?,
        realm_access: json::<RealmAccess>(row, "realm_access", &slug)?,
        prompt_config: json::<Option<PromptConfig>>(row, "prompt_config", &slug)?,
        resource_access: json::<Option<ResourceAccess>>(row, "resource_access", &slug)?,
        version: row.try_get::<Option<i32>, _>("version")?.unwrap_or(1),
        slug,
    })
}

fn druid_from_row(row: &PgRow) -> Result<DruidDefinition> {
    let slug: String = row.try_get("slug_id")?;
    let realm_access: Value = json(row, "realm_access", &slug)?;
    let llm: LlmConfig = json(row, "llm_config", &slug)?;
    Ok(DruidDefinition {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        status: row.try_get("status")?,
        specialization: json(row, "specialization", &slug)?,
        accessible_realms: accessible_realms(&realm_access),
        prompt_config: json::<Option<PromptConfig>>(row, "prompt_config", &slug)?,
        system_prompt: llm.system_prompt,
        resource_access: json::<Option<ResourceAccess>>(row, "resource_access", &slug)?,
        slug,
    })
}

// Macros (not consts) so queries stay `&'static str` literals, as sqlx requires.
macro_rules! realm_columns {
    () => {
        "id, slug_id, name, description, type, status, configuration, mcp_servers"
    };
}
macro_rules! agent_columns {
    () => {
        "id, slug_id, name, description, status, capabilities, specialization, personality, \
         mcp_tools, tool_permissions, llm_config, realm_access, prompt_config, \
         resource_access, version"
    };
}

#[async_trait]
impl RealmStore for PgRealmStore {
    async fn realm(&self, slug: &str) -> Result<Option<Realm>> {
        const SQL: &str = concat!(
            "SELECT ",
            realm_columns!(),
            " FROM druids_core.realms WHERE slug_id = $1"
        );
        sqlx::query(SQL)
            .bind(slug)
            .fetch_optional(&self.pool)
            .await?
            .as_ref()
            .map(realm_from_row)
            .transpose()
    }

    async fn elementals_for_realm(&self, realm_slug: &str) -> Result<Vec<ElementalDefinition>> {
        const SQL: &str = concat!(
            "SELECT ",
            agent_columns!(),
            " FROM druids_core.agents \
             WHERE type = 'elemental' AND status = 'active' \
               AND realm_access->>'boundRealmId' = $1 \
             ORDER BY slug_id"
        );
        sqlx::query(SQL)
            .bind(realm_slug)
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(elemental_from_row)
            .collect()
    }

    async fn model_configuration(&self, id: &str) -> Result<Option<ModelConfiguration>> {
        let row = sqlx::query(
            "SELECT id, name, provider, model, temperature, max_tokens, top_p, \
                    system_prompt_prefix, is_default, is_active \
             FROM druids_core.model_configurations WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        Ok(Some(ModelConfiguration {
            id: r.try_get("id")?,
            name: r.try_get("name")?,
            provider: r.try_get("provider")?,
            model: r.try_get("model")?,
            temperature: r.try_get("temperature")?,
            max_tokens: r.try_get("max_tokens")?,
            top_p: r.try_get("top_p")?,
            system_prompt_prefix: r.try_get("system_prompt_prefix")?,
            is_default: r.try_get::<Option<bool>, _>("is_default")?.unwrap_or(false),
            is_active: r.try_get::<Option<bool>, _>("is_active")?.unwrap_or(true),
        }))
    }

    async fn user_by_oidc(&self, issuer: &str, subject: &str) -> Result<Option<UserRecord>> {
        let row = sqlx::query(
            "SELECT u.id, u.email, u.display_name, \
                    COALESCE(array_agg(r.role) FILTER (WHERE r.role IS NOT NULL), '{}') AS roles \
             FROM druids_core.users u \
             LEFT JOIN druids_core.user_roles r ON r.user_id = u.id \
             WHERE u.oidc_issuer = $1 AND u.oidc_subject = $2 AND u.status = 'active' \
             GROUP BY u.id",
        )
        .bind(issuer)
        .bind(subject)
        .fetch_optional(&self.pool)
        .await?;
        let Some(r) = row else { return Ok(None) };
        Ok(Some(UserRecord {
            id: r.try_get("id")?,
            email: r.try_get("email")?,
            display_name: r.try_get("display_name")?,
            roles: r.try_get("roles")?,
        }))
    }

    async fn assumable_druids(&self, user: &UserRecord) -> Result<Vec<DruidDefinition>> {
        // druid_id grants may hold the slug or the legacy UUID.
        const SQL: &str = "SELECT a.id, a.slug_id, a.name, a.description, a.status, \
                a.specialization, a.realm_access, a.prompt_config, a.llm_config, a.resource_access \
             FROM druids_core.agents a \
             WHERE a.type = 'druid' AND a.status = 'active' AND ( \
                $2 \
                OR EXISTS (SELECT 1 FROM druids_core.user_assumable_druids x \
                           WHERE x.user_id = $1 AND x.druid_id IN (a.slug_id, a.id::text)) \
                OR EXISTS (SELECT 1 FROM druids_core.group_assumable_druids g \
                           JOIN druids_core.user_group_memberships m ON m.group_key = g.group_key \
                           WHERE m.user_id = $1 AND g.druid_id IN (a.slug_id, a.id::text))) \
             ORDER BY a.slug_id";
        sqlx::query(SQL)
            .bind(user.id)
            .bind(user.is_admin())
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(druid_from_row)
            .collect()
    }

    async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }
}
