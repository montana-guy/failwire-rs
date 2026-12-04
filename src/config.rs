//! Loads failwire.config.json. API keys come from environment variables, never the file.

use crate::provider::{PricePerMtok, Provider};
use serde::Deserialize;
use std::env;
use std::fmt;
use std::fs;
use std::path::Path;

#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, Deserialize)]
struct ProviderFile {
    name: String,
    base_url: String,
    model: String,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    models: Option<Vec<String>>,
    #[serde(default)]
    key_env: Option<String>,
    #[serde(default)]
    price_per_mtok: Option<PricePerMtok>,
    #[serde(default)]
    disabled: bool,
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default)]
    access_token_env: Option<String>,
    providers: Vec<ProviderFile>,
}

fn default_host() -> String {
    "127.0.0.1".to_string()
}

fn default_port() -> u16 {
    4141
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub access_token: Option<String>,
    pub providers: Vec<Provider>,
}

pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let text = fs::read_to_string(path).map_err(|_| {
        ConfigError(format!(
            "No config at {}. Copy failwire.config.example.json to failwire.config.json.",
            path.display()
        ))
    })?;
    load_config_str(&text, &|k| env::var(k).ok())
}

pub fn load_config_str(
    text: &str,
    resolve_env: &dyn Fn(&str) -> Option<String>,
) -> Result<Config, ConfigError> {
    let cfg: ConfigFile = serde_json::from_str(text)
        .map_err(|e| ConfigError(format!("Config is not valid JSON: {e}")))?;
    if cfg.providers.is_empty() {
        return Err(ConfigError(
            "Config needs a non-empty \"providers\" list.".to_string(),
        ));
    }
    let mut providers = Vec::new();
    for (i, p) in cfg.providers.into_iter().enumerate() {
        if p.name.is_empty() {
            return Err(ConfigError(format!("providers[{i}] is missing \"name\".")));
        }
        if p.base_url.is_empty() {
            return Err(ConfigError(format!(
                "providers[{i}] is missing \"base_url\"."
            )));
        }
        if p.model.is_empty() {
            return Err(ConfigError(format!("providers[{i}] is missing \"model\".")));
        }
        if !(p.base_url.starts_with("http://") || p.base_url.starts_with("https://")) {
            return Err(ConfigError(format!(
                "providers[{i}].base_url must start with http:// or https://"
            )));
        }
        let api_key = p.key_env.as_deref().and_then(resolve_env);
        // A provider whose key isn't set is skipped, not fatal.
        let disabled = p.disabled || (p.key_env.is_some() && api_key.is_none());
        providers.push(Provider {
            base_url: p.base_url.trim_end_matches('/').to_string(),
            tier: p.tier.unwrap_or_else(|| "smart".to_string()),
            models: p.models.unwrap_or_else(|| vec![p.model.clone()]),
            name: p.name,
            model: p.model,
            api_key,
            price_per_mtok: p.price_per_mtok,
            disabled,
        });
    }
    let access_token = cfg.access_token_env.as_deref().and_then(resolve_env);
    Ok(Config {
        host: cfg.host,
        port: cfg.port,
        access_token,
        providers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn missing_key_disables_provider() {
        let text = r#"{"providers": [{"name": "d", "base_url": "https://x/v1/", "model": "m", "key_env": "NOPE_KEY"}]}"#;
        let empty = env(&[]);
        let cfg = load_config_str(text, &|k| empty.get(k).cloned()).unwrap();
        assert!(cfg.providers[0].disabled);
        assert_eq!(cfg.providers[0].base_url, "https://x/v1");
        let with_key = env(&[("NOPE_KEY", "k")]);
        let cfg = load_config_str(text, &|k| with_key.get(k).cloned()).unwrap();
        assert!(!cfg.providers[0].disabled);
    }

    #[test]
    fn rejects_bad_config() {
        assert!(load_config_str(r#"{"providers": []}"#, &|_| None).is_err());
        assert!(load_config_str(
            r#"{"providers": [{"name": "x", "base_url": "ftp://x", "model": "m"}]}"#,
            &|_| None
        )
        .is_err());
        // Missing a required field is a parse error.
        assert!(load_config_str(
            r#"{"providers": [{"name": "x", "base_url": "https://x/v1"}]}"#,
            &|_| None
        )
        .is_err());
    }

    #[test]
    fn example_config_loads() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("failwire.config.example.json");
        let cfg = load_config(&path).unwrap();
        assert!(!cfg.providers[0].disabled); // ollama needs no key
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 4141);
    }
}
