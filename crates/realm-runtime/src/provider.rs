//! Maps an agentdruids [`ModelBinding`] onto a GDK (oi-kit) provider.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use oi_kit_provider_types::{base::Provider, model::ModelConfig};
use oi_kit_providers::{
    anthropic::{ANTHROPIC_API_VERSION, AnthropicProviderBuilder},
    api_client::{ApiClient, AuthMethod},
    ollama::OllamaProviderBuilder,
    openai::OpenAiProviderBuilder,
};
use realm_core::model::ModelBinding;

use crate::RuntimeSettings;

fn client(base_url: &str, auth: AuthMethod) -> Result<ApiClient> {
    ApiClient::new_with_tls(base_url.to_owned(), auth, None)
        .with_context(|| format!("creating API client for {base_url}"))
}

/// Build the provider for `binding.provider`. agentdruids allows
/// `ollama | openai | anthropic | local`; `local` is treated as Ollama.
pub fn build_provider(
    binding: &ModelBinding,
    settings: &RuntimeSettings,
) -> Result<Arc<dyn Provider>> {
    let cfg = &settings.providers;
    let env_key = |name: &str| settings.secret(name);
    let provider: Arc<dyn Provider> = match binding.provider.as_str() {
        "ollama" | "local" => {
            let auth =
                env_key("OLLAMA_API_KEY").map_or(AuthMethod::NoAuth, AuthMethod::BearerToken);
            Arc::new(OllamaProviderBuilder::new(client(&cfg.ollama_url, auth)?).build())
        }
        "openai" => {
            let key = env_key("OPENAI_API_KEY").context("OPENAI_API_KEY is not set")?;
            Arc::new(
                OpenAiProviderBuilder::new(client(&cfg.openai_url, AuthMethod::BearerToken(key))?)
                    .build(),
            )
        }
        "anthropic" => {
            let key = env_key("ANTHROPIC_API_KEY").context("ANTHROPIC_API_KEY is not set")?;
            let auth = AuthMethod::ApiKey {
                header_name: "x-api-key".into(),
                key,
            };
            let api = client(&cfg.anthropic_url, auth)?
                .with_header("anthropic-version", ANTHROPIC_API_VERSION)?;
            Arc::new(AnthropicProviderBuilder::new(api).build())
        }
        other => bail!("unsupported model provider `{other}`"),
    };
    Ok(provider)
}

pub fn model_config(binding: &ModelBinding) -> ModelConfig {
    ModelConfig::new(&binding.model)
        .with_temperature(binding.temperature.map(|t| t as f32))
        .with_max_tokens(binding.max_tokens.and_then(|t| i32::try_from(t).ok()))
}
