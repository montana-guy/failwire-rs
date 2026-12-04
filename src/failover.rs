//! Provider pool: picks the next healthy provider and tracks cooldowns.
//!
//! Same rules as the Python original:
//!   429            -> cool down for Retry-After (or 60 s), try next
//!   401 / 402 / 403 -> cool down 1 h, try next
//!   5xx / unreachable -> cool down 30 s, try next
//!   other 4xx      -> the request itself is bad; no failover

use crate::provider::Provider;
use serde::Serialize;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

pub const COOLDOWN_RATE_LIMIT: u64 = 60; // 429 without Retry-After
pub const COOLDOWN_QUOTA: u64 = 60 * 60; // 401/402/403: bad key or out of credit
pub const COOLDOWN_SERVER: u64 = 30; // 5xx or network error

#[derive(Debug, Clone)]
struct ProviderState {
    provider: Provider,
    cooldown_until: Option<Instant>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProviderStatus {
    pub name: String,
    pub tier: String,
    pub model: String,
    pub disabled: bool,
    pub healthy: bool,
    pub cooldown_sec: u64,
    pub last_error: Option<String>,
}

pub struct Pool {
    states: RwLock<Vec<ProviderState>>,
    now: Arc<dyn Fn() -> Instant + Send + Sync>,
}

fn matches(state: &ProviderState, requested: &str) -> bool {
    if state.provider.disabled {
        return false;
    }
    if requested.is_empty() || requested == "auto" {
        return true;
    }
    if let Some(tier) = requested.strip_prefix("pool:") {
        return state.provider.tier == tier;
    }
    state.provider.models.iter().any(|m| m == requested)
}

impl Pool {
    pub fn new(providers: Vec<Provider>) -> Self {
        Self::with_clock(providers, Arc::new(Instant::now))
    }

    pub fn with_clock(
        providers: Vec<Provider>,
        now: Arc<dyn Fn() -> Instant + Send + Sync>,
    ) -> Self {
        Pool {
            states: RwLock::new(
                providers
                    .into_iter()
                    .map(|p| ProviderState {
                        provider: p,
                        cooldown_until: None,
                        last_error: None,
                    })
                    .collect(),
            ),
            now,
        }
    }

    fn now(&self) -> Instant {
        (self.now)()
    }

    /// Providers that can serve `requested`, in priority order, healthy only.
    pub fn candidates(&self, requested: &str) -> Vec<Provider> {
        let now = self.now();
        let states = self.states.read().unwrap();
        let found: Vec<&ProviderState> =
            states.iter().filter(|s| matches(s, requested)).collect();
        let healthy: Vec<Provider> = found
            .iter()
            .filter(|s| s.cooldown_until.map_or(true, |until| until <= now))
            .map(|s| s.provider.clone())
            .collect();
        if !healthy.is_empty() {
            return healthy;
        }
        // Everything is cooling down: try the one that recovers soonest.
        if let Some(s) = found.iter().min_by_key(|s| s.cooldown_until.unwrap_or(now)) {
            return vec![s.provider.clone()];
        }
        Vec::new()
    }

    /// Put the provider on cooldown. Returns true if the caller should fail over.
    pub fn record_failure(
        &self,
        name: &str,
        status: Option<u16>,
        retry_after: Option<u64>,
        message: &str,
    ) -> bool {
        let secs = match status {
            Some(429) => retry_after.unwrap_or(COOLDOWN_RATE_LIMIT),
            Some(401) | Some(402) | Some(403) => COOLDOWN_QUOTA,
            Some(s) if s >= 500 => COOLDOWN_SERVER,
            None => COOLDOWN_SERVER,
            _ => return false, // other 4xx: the request itself is bad
        };
        let mut states = self.states.write().unwrap();
        if let Some(s) = states.iter_mut().find(|s| s.provider.name == name) {
            s.cooldown_until = Some(self.now() + Duration::from_secs(secs));
            let status_text = status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "network".to_string());
            let detail: String = message.chars().take(200).collect();
            s.last_error = Some(format!("{status_text}: {detail}"));
        }
        true
    }

    pub fn record_success(&self, name: &str) {
        let mut states = self.states.write().unwrap();
        if let Some(s) = states.iter_mut().find(|s| s.provider.name == name) {
            s.cooldown_until = None;
            s.last_error = None;
        }
    }

    pub fn status(&self) -> Vec<ProviderStatus> {
        let now = self.now();
        let states = self.states.read().unwrap();
        states
            .iter()
            .map(|s| {
                let healthy =
                    !s.provider.disabled && s.cooldown_until.map_or(true, |until| until <= now);
                let cooldown_sec = match s.cooldown_until {
                    Some(until) if until > now => {
                        until.duration_since(now).as_secs_f64().ceil() as u64
                    }
                    _ => 0,
                };
                ProviderStatus {
                    name: s.provider.name.clone(),
                    tier: s.provider.tier.clone(),
                    model: s.provider.model.clone(),
                    disabled: s.provider.disabled,
                    healthy,
                    cooldown_sec,
                    last_error: s.last_error.clone(),
                }
            })
            .collect()
    }

    /// Model names for GET /v1/models: "auto", one "pool:<tier>" per tier,
    /// then every model name in config order, deduplicated.
    pub fn model_names(&self) -> Vec<String> {
        let states = self.states.read().unwrap();
        let mut names = vec!["auto".to_string()];
        let mut tiers: Vec<String> = states.iter().map(|s| s.provider.tier.clone()).collect();
        tiers.sort();
        tiers.dedup();
        for tier in tiers {
            names.push(format!("pool:{tier}"));
        }
        for s in states.iter() {
            for m in &s.provider.models {
                if !names.contains(m) {
                    names.push(m.clone());
                }
            }
        }
        names
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn providers() -> Vec<Provider> {
        vec![
            Provider {
                name: "a".into(),
                base_url: "http://x".into(),
                model: "m-a".into(),
                tier: "cheap".into(),
                models: vec!["m-a".into()],
                api_key: None,
                price_per_mtok: None,
                disabled: false,
            },
            Provider {
                name: "b".into(),
                base_url: "http://x".into(),
                model: "m-b".into(),
                tier: "smart".into(),
                models: vec!["m-b".into(), "m-b2".into()],
                api_key: None,
                price_per_mtok: None,
                disabled: false,
            },
            Provider {
                name: "c".into(),
                base_url: "http://x".into(),
                model: "m-c".into(),
                tier: "cheap".into(),
                models: vec!["m-c".into()],
                api_key: None,
                price_per_mtok: None,
                disabled: true,
            },
        ]
    }

    fn pool() -> (Pool, Arc<Mutex<Instant>>) {
        let clock = Arc::new(Mutex::new(Instant::now()));
        let clock2 = clock.clone();
        let now: Arc<dyn Fn() -> Instant + Send + Sync> =
            Arc::new(move || *clock2.lock().unwrap());
        (Pool::with_clock(providers(), now), clock)
    }

    fn names(pool: &Pool, requested: &str) -> Vec<String> {
        pool.candidates(requested)
            .into_iter()
            .map(|p| p.name)
            .collect()
    }

    #[test]
    fn routing() {
        let (pool, _) = pool();
        assert_eq!(names(&pool, "auto"), vec!["a", "b"]);
        assert_eq!(names(&pool, "pool:cheap"), vec!["a"]);
        assert_eq!(names(&pool, "m-b2"), vec!["b"]);
        assert!(names(&pool, "nope").is_empty());
    }

    #[test]
    fn cooldown_and_recovery() {
        let (pool, clock) = pool();
        assert!(pool.record_failure("a", Some(429), Some(10), "slow down"));
        assert_eq!(names(&pool, "auto"), vec!["b"]);
        *clock.lock().unwrap() += Duration::from_secs(11);
        assert_eq!(names(&pool, "auto"), vec!["a", "b"]);
    }

    #[test]
    fn rate_limit_defaults_to_60s() {
        let (pool, clock) = pool();
        assert!(pool.record_failure("a", Some(429), None, "slow down"));
        *clock.lock().unwrap() += Duration::from_secs(59);
        assert_eq!(names(&pool, "auto"), vec!["b"]);
        *clock.lock().unwrap() += Duration::from_secs(2);
        assert_eq!(names(&pool, "auto"), vec!["a", "b"]);
    }

    #[test]
    fn bad_request_does_not_fail_over() {
        let (pool, _) = pool();
        assert!(!pool.record_failure("a", Some(400), None, "bad"));
        assert!(!pool.record_failure("a", Some(404), None, "not found"));
        assert!(!pool.record_failure("a", Some(422), None, "bad"));
    }

    #[test]
    fn all_cooling_returns_soonest() {
        let (pool, _) = pool();
        pool.record_failure("a", Some(402), None, "no credit"); // 1 hour
        pool.record_failure("b", Some(500), None, "boom"); // 30 s
        assert_eq!(names(&pool, "auto"), vec!["b"]);
    }

    #[test]
    fn network_error_cools_down_30s() {
        let (pool, clock) = pool();
        assert!(pool.record_failure("a", None, None, "dns failure"));
        assert_eq!(names(&pool, "auto"), vec!["b"]);
        *clock.lock().unwrap() += Duration::from_secs(31);
        assert_eq!(names(&pool, "auto"), vec!["a", "b"]);
    }

    #[test]
    fn success_clears_cooldown() {
        let (pool, _) = pool();
        pool.record_failure("a", Some(500), None, "boom");
        assert_eq!(names(&pool, "auto"), vec!["b"]);
        pool.record_success("a");
        assert_eq!(names(&pool, "auto"), vec!["a", "b"]);
    }
}
