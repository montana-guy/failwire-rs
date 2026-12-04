//! Usage and cost tracking, persisted to a JSON file.
//! Same shape as the Python original: {"providers": {...}, "recent": [...]}.

use crate::provider::Provider;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderStats {
    #[serde(default)]
    pub requests: u64,
    #[serde(default)]
    pub failures: u64,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentEntry {
    /// Milliseconds since the Unix epoch (dashboard renders it with `new Date(at_ms)`).
    pub at_ms: u64,
    pub provider: String,
    pub model: String,
    pub ok: bool,
    pub ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct UsageData {
    #[serde(default)]
    providers: HashMap<String, ProviderStats>,
    #[serde(default)]
    recent: Vec<RecentEntry>,
}

pub struct Usage {
    path: Option<PathBuf>,
    data: RwLock<UsageData>,
}

impl Usage {
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut data = UsageData::default();
        if let Some(p) = &path {
            if let Ok(text) = fs::read_to_string(p) {
                if let Ok(loaded) = serde_json::from_str::<UsageData>(&text) {
                    data = loaded;
                }
            }
        }
        Usage {
            path,
            data: RwLock::new(data),
        }
    }

    pub fn record(
        &self,
        provider: &Provider,
        model: &str,
        ok: bool,
        ms: u64,
        prompt_tokens: u64,
        completion_tokens: u64,
    ) {
        {
            let mut data = self.data.write().unwrap();
            let s = data.providers.entry(provider.name.clone()).or_default();
            s.requests += 1;
            if !ok {
                s.failures += 1;
            }
            s.prompt_tokens += prompt_tokens;
            s.completion_tokens += completion_tokens;
            if let Some(price) = &provider.price_per_mtok {
                s.cost_usd += (prompt_tokens as f64 * price.input
                    + completion_tokens as f64 * price.output)
                    / 1_000_000.0;
            }
            data.recent.insert(
                0,
                RecentEntry {
                    at_ms: SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0),
                    provider: provider.name.clone(),
                    model: model.to_string(),
                    ok,
                    ms,
                    prompt_tokens,
                    completion_tokens,
                },
            );
            data.recent.truncate(50);
        }
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let text = match serde_json::to_string_pretty(&*self.data.read().unwrap()) {
            Ok(t) => t,
            Err(_) => return,
        };
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, text).is_err() {
            return;
        }
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    pub fn summary(&self) -> Value {
        serde_json::to_value(&*self.data.read().unwrap())
            .unwrap_or_else(|_| serde_json::json!({"providers": {}, "recent": []}))
    }
}

/// Pull token counts out of a JSON body or the tail of an SSE stream.
///
/// Uses the last count after the last "usage" key, so nested objects such as
/// prompt_tokens_details don't break it.
pub fn extract_usage(text: &str) -> (u64, u64) {
    let Some(at) = text.rfind("\"usage\"") else {
        return (0, 0);
    };
    let tail = &text[at..];
    (
        number_after(tail, "\"prompt_tokens\""),
        number_after(tail, "\"completion_tokens\""),
    )
}

fn number_after(text: &str, key: &str) -> u64 {
    let Some(pos) = text.find(key) else {
        return 0;
    };
    let rest = &text[pos + key.len()..];
    let Some(colon) = rest.find(':') else {
        return 0;
    };
    let digits: String = rest[colon + 1..]
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_plain_json() {
        assert_eq!(
            extract_usage(r#"{"usage":{"prompt_tokens":4,"completion_tokens":6}}"#),
            (4, 6)
        );
        assert_eq!(extract_usage("no usage here"), (0, 0));
    }

    #[test]
    fn extract_ignores_nested_details() {
        let nested = r#"{"usage":{"prompt_tokens":21,"prompt_tokens_details":{"cached_tokens":0},"completion_tokens":7,"total_tokens":28}}"#;
        assert_eq!(extract_usage(nested), (21, 7));
    }

    #[test]
    fn extract_uses_last_usage_block() {
        let two = r#"{"usage":{"prompt_tokens":1,"completion_tokens":1}} {"usage":{"prompt_tokens":9,"completion_tokens":8}}"#;
        assert_eq!(extract_usage(two), (9, 8));
    }
}
