//! User login for agentrealm (DESIGN §7.2).
//!
//! * OAuth 2.0 **device authorization grant** (RFC 8628) against the
//!   agentdruids issuer, suitable for terminals, SSH and headless nodes.
//! * A per-user credential cache (`credentials.json`, mode 0600) shared by
//!   `agentrealm login` and the `agentrealm acp` processes it later serves.
//! * Access-token validation through the issuer's userinfo endpoint, as
//!   agentdruids does today. Local JWKS/`aud` validation is a follow-up.
//!
//! Browser PKCE (loopback redirect) is planned alongside this.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use realm_core::{access::UserIdentity, config::AuthConfig};
use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("not logged in; run `agentrealm login`")]
    NotLoggedIn,
    #[error("login expired; run `agentrealm login`")]
    Expired,
    #[error("login was denied")]
    Denied,
    #[error("login code expired before it was approved")]
    CodeExpired,
    #[error("identity provider error: {0}")]
    Provider(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("credential cache: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, AuthError>;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Deserialize)]
struct Discovery {
    token_endpoint: String,
    userinfo_endpoint: String,
    device_authorization_endpoint: Option<String>,
}

/// The response to a device authorization request (RFC 8628 §3.2).
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
}

fn default_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct TokenError {
    error: String,
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UserInfo {
    sub: String,
    email: Option<String>,
    name: Option<String>,
}

/// Cached login for one issuer + client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub issuer: String,
    pub client_id: String,
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Unix seconds.
    pub expires_at: u64,
    pub subject: String,
    pub email: Option<String>,
}

impl Credentials {
    /// Treat tokens within a minute of expiry as expired.
    fn is_fresh(&self) -> bool {
        self.expires_at > now() + 60
    }
}

/// The credential cache file.
pub struct CredentialStore {
    path: PathBuf,
}

impl CredentialStore {
    pub fn new(cfg: &AuthConfig) -> Self {
        let path = cfg
            .credentials_path
            .clone()
            .unwrap_or_else(default_credentials_path);
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Credentials for this issuer + client, if any are cached.
    pub fn load(&self, cfg: &AuthConfig) -> Result<Option<Credentials>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let all: Vec<Credentials> = serde_json::from_str(&text).unwrap_or_default();
        Ok(all
            .into_iter()
            .find(|c| c.issuer == cfg.issuer && c.client_id == cfg.client_id))
    }

    pub fn save(&self, creds: &Credentials) -> Result<()> {
        let mut all: Vec<Credentials> = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        all.retain(|c| !(c.issuer == creds.issuer && c.client_id == creds.client_id));
        all.push(creds.clone());
        self.write(&all)
    }

    /// Remove the login for this issuer + client. Returns whether one existed.
    pub fn clear(&self, cfg: &AuthConfig) -> Result<bool> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Ok(false);
        };
        let mut all: Vec<Credentials> = serde_json::from_str(&text).unwrap_or_default();
        let before = all.len();
        all.retain(|c| !(c.issuer == cfg.issuer && c.client_id == cfg.client_id));
        self.write(&all)?;
        Ok(all.len() != before)
    }

    fn write(&self, all: &[Credentials]) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
            restrict(dir, 0o700)?;
        }
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(all).unwrap_or_default())?;
        restrict(&tmp, 0o600)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

fn default_credentials_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("agentrealm").join("credentials.json")
}

/// OIDC client for the configured issuer.
pub struct OidcClient {
    cfg: AuthConfig,
    http: reqwest::Client,
}

impl OidcClient {
    pub fn new(cfg: AuthConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { cfg, http })
    }

    pub fn config(&self) -> &AuthConfig {
        &self.cfg
    }

    /// Back-channel URL: endpoints are advertised under the public issuer, but
    /// this process may need to reach them through `internal_issuer`.
    fn back_channel(&self, url: &str) -> String {
        match &self.cfg.internal_issuer {
            Some(internal) => url.replacen(&self.cfg.issuer, internal, 1),
            None => url.to_owned(),
        }
    }

    async fn discovery(&self) -> Result<Discovery> {
        let base = self
            .cfg
            .internal_issuer
            .as_ref()
            .unwrap_or(&self.cfg.issuer);
        let url = format!(
            "{}/.well-known/openid-configuration",
            base.trim_end_matches('/')
        );
        let resp = self.http.get(url).send().await?.error_for_status()?;
        Ok(resp.json().await?)
    }

    /// Start a device login (RFC 8628 §3.1).
    pub async fn start_device_login(&self) -> Result<DeviceAuthorization> {
        let disc = self.discovery().await?;
        let endpoint = disc.device_authorization_endpoint.ok_or_else(|| {
            AuthError::Provider("issuer does not support the device authorization grant".into())
        })?;
        let resp = self
            .http
            .post(self.back_channel(&endpoint))
            .form(&[
                ("client_id", self.cfg.client_id.as_str()),
                ("scope", self.cfg.scopes.as_str()),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(AuthError::Provider(resp.text().await.unwrap_or_default()));
        }
        Ok(resp.json().await?)
    }

    /// Poll the token endpoint until the user approves, denies, or the code
    /// expires (RFC 8628 §3.4–3.5), then record the identity.
    pub async fn finish_device_login(&self, device: &DeviceAuthorization) -> Result<Credentials> {
        let disc = self.discovery().await?;
        let deadline = now() + device.expires_in;
        let mut interval = device.interval.max(1);
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if now() > deadline {
                return Err(AuthError::CodeExpired);
            }
            let resp = self
                .http
                .post(self.back_channel(&disc.token_endpoint))
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", device.device_code.as_str()),
                    ("client_id", self.cfg.client_id.as_str()),
                ])
                .send()
                .await?;
            if resp.status().is_success() {
                let tokens: TokenResponse = resp.json().await?;
                return self.credentials(&disc, tokens).await;
            }
            let err: TokenError = resp
                .json()
                .await
                .map_err(|e| AuthError::Provider(e.to_string()))?;
            match err.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => interval += 5,
                "access_denied" => return Err(AuthError::Denied),
                "expired_token" => return Err(AuthError::CodeExpired),
                other => {
                    return Err(AuthError::Provider(format!(
                        "{other}: {}",
                        err.error_description.unwrap_or_default()
                    )));
                }
            }
        }
    }

    async fn credentials(&self, disc: &Discovery, tokens: TokenResponse) -> Result<Credentials> {
        let info = self.userinfo_at(disc, &tokens.access_token).await?;
        Ok(Credentials {
            issuer: self.cfg.issuer.clone(),
            client_id: self.cfg.client_id.clone(),
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at: now() + tokens.expires_in.unwrap_or(3600),
            subject: info.sub,
            email: info.email,
        })
    }

    async fn userinfo_at(&self, disc: &Discovery, access_token: &str) -> Result<UserInfo> {
        let resp = self
            .http
            .get(self.back_channel(&disc.userinfo_endpoint))
            .bearer_auth(access_token)
            .send()
            .await?;
        match resp.status().as_u16() {
            200 => Ok(resp.json().await?),
            401 | 403 => Err(AuthError::Expired),
            _ => Err(AuthError::Provider(resp.text().await.unwrap_or_default())),
        }
    }

    async fn refresh(&self, disc: &Discovery, creds: &Credentials) -> Result<Credentials> {
        let refresh_token = creds.refresh_token.as_deref().ok_or(AuthError::Expired)?;
        let resp = self
            .http
            .post(self.back_channel(&disc.token_endpoint))
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", self.cfg.client_id.as_str()),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(AuthError::Expired);
        }
        let mut tokens: TokenResponse = resp.json().await?;
        // Issuers may omit a rotated refresh token; keep the current one.
        if tokens.refresh_token.is_none() {
            tokens.refresh_token = creds.refresh_token.clone();
        }
        self.credentials(disc, tokens).await
    }

    /// The logged-in user: loads cached credentials, refreshes them if
    /// needed, and validates the access token with the issuer.
    pub async fn current_identity(&self, store: &CredentialStore) -> Result<UserIdentity> {
        let mut creds = store.load(&self.cfg)?.ok_or(AuthError::NotLoggedIn)?;
        let disc = self.discovery().await?;
        if !creds.is_fresh() {
            creds = self.refresh(&disc, &creds).await?;
            store.save(&creds)?;
        }
        let info = match self.userinfo_at(&disc, &creds.access_token).await {
            Err(AuthError::Expired) => {
                creds = self.refresh(&disc, &creds).await?;
                store.save(&creds)?;
                self.userinfo_at(&disc, &creds.access_token).await?
            }
            other => other?,
        };
        Ok(UserIdentity {
            issuer: self.cfg.issuer.clone(),
            subject: info.sub,
            email: info.email,
            name: info.name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(path: PathBuf) -> AuthConfig {
        AuthConfig {
            issuer: "http://issuer".into(),
            internal_issuer: Some("http://internal".into()),
            client_id: "agentrealm".into(),
            scopes: "openid".into(),
            credentials_path: Some(path),
        }
    }

    fn creds(issuer: &str) -> Credentials {
        Credentials {
            issuer: issuer.into(),
            client_id: "agentrealm".into(),
            access_token: "at".into(),
            refresh_token: Some("rt".into()),
            expires_at: now() + 3600,
            subject: "sub".into(),
            email: Some("user@druids.dev".into()),
        }
    }

    #[test]
    fn credential_cache_roundtrip_is_private_and_per_issuer() {
        let dir = std::env::temp_dir().join(format!("agentrealm-test-{}", now()));
        let path = dir.join("credentials.json");
        let cfg = cfg(path.clone());
        let store = CredentialStore::new(&cfg);

        assert!(store.load(&cfg).unwrap().is_none());
        store.save(&creds("http://other")).unwrap();
        store.save(&creds("http://issuer")).unwrap();
        assert_eq!(store.load(&cfg).unwrap().unwrap().issuer, "http://issuer");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert!(store.clear(&cfg).unwrap());
        assert!(store.load(&cfg).unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn back_channel_rewrites_only_the_issuer_prefix() {
        let client = OidcClient::new(cfg(PathBuf::from("/dev/null"))).unwrap();
        assert_eq!(
            client.back_channel("http://issuer/token"),
            "http://internal/token"
        );
        assert_eq!(
            client.back_channel("http://elsewhere/token"),
            "http://elsewhere/token"
        );
    }
}
