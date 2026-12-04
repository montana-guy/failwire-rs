//! Run with: cargo run --release -- [path/to/failwire.config.json]

mod config;
mod dashboard;
mod failover;
mod provider;
mod server;
mod usage;

use std::path::{Path, PathBuf};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = args.get(1).map(String::as_str).unwrap_or("failwire.config.json");
    let cfg = match config::load_config(Path::new(path)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("failwire-rs: {e}");
            std::process::exit(1);
        }
    };
    if !matches!(cfg.host.as_str(), "127.0.0.1" | "localhost" | "::1")
        && cfg.access_token.is_none()
    {
        eprintln!(
            "failwire-rs: refusing to listen beyond localhost without access_token_env set."
        );
        std::process::exit(1);
    }
    let usage_path = std::fs::canonicalize(path)
        .unwrap_or_else(|_| PathBuf::from(path))
        .parent()
        .map(|p| p.join("data").join("usage.json"));

    let pool = std::sync::Arc::new(failover::Pool::new(cfg.providers.clone()));
    let usage = std::sync::Arc::new(usage::Usage::new(usage_path));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .unwrap_or_else(|e| {
            eprintln!("failwire-rs: could not build HTTP client: {e}");
            std::process::exit(1);
        });
    let state = server::AppState {
        pool: pool.clone(),
        usage,
        client,
        access_token: cfg.access_token.clone(),
    };

    println!(
        "failwire-rs listening on http://{}:{}  (dashboard at /)",
        cfg.host, cfg.port
    );
    for p in pool.status() {
        let st = if p.disabled {
            "off (no key set)"
        } else {
            "ready"
        };
        println!("  [{:>5}] {:<14} {:<28} {}", p.tier, p.name, p.model, st);
    }

    let listener = match tokio::net::TcpListener::bind((cfg.host.as_str(), cfg.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failwire-rs: could not bind {}:{}: {e}", cfg.host, cfg.port);
            std::process::exit(1);
        }
    };
    if let Err(e) = axum::serve(listener, server::build_app(state)).await {
        eprintln!("failwire-rs: server error: {e}");
        std::process::exit(1);
    }
}
