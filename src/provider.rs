//! One upstream AI endpoint: base URL, model, key, price.
//!
//! API keys live in environment variables and are resolved in config.rs;
//! this module only carries the resolved values.

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PricePerMtok {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
}

#[derive(Debug, Clone)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub tier: String,
    pub models: Vec<String>,
    pub api_key: Option<String>,
    pub price_per_mtok: Option<PricePerMtok>,
    pub disabled: bool,
}

/// The model name to send upstream: the requested one if this provider
/// serves it, otherwise the provider's default model.
pub fn upstream_model(provider: &Provider, requested: &str) -> String {
    if provider.models.iter().any(|m| m == requested) {
        requested.to_string()
    } else {
        provider.model.clone()
    }
}

pub fn authorization_header(provider: &Provider) -> Option<String> {
    provider
        .api_key
        .as_ref()
        .map(|k| format!("Bearer {k}"))
}
