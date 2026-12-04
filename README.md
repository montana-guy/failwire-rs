Rust rewrite of my Python gateway. Same job. Way less memory. One binary. No runtime.

# failwire-rs

[![CI](https://github.com/montana-guy/failwire-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/montana-guy/failwire-rs/actions)

One local AI endpoint, many providers. If one is rate-limited, out of credit, or down,
failwire-rs moves your request to the next one automatically. A live dashboard shows what
answered, what failed, tokens used, and estimated cost.

This is a Rust rewrite of [failwire](https://github.com/montana-guy/failwire) (Python).
Same config file format, same failover rules, same OpenAI-compatible API — one static
binary instead of a Python runtime.

- **One binary**: `cargo build --release`, copy the binary, run it. No runtime.
- **OpenAI-compatible**: point any tool that takes an OpenAI base URL at `http://127.0.0.1:4141/v1`.
- **Free tier included**: a local Ollama model works with no API key.
- **Your keys stay in environment variables**, never in the config file.
- **No subscription scraping**: failwire-rs uses API keys and local models only. It never reads your
  Claude, ChatGPT, or other app logins.

## Quick start

```powershell
cargo build --release
copy failwire.config.example.json failwire.config.json
$env:DEEPSEEK_API_KEY=<redacted>
.\target\release\failwire-rs.exe
```

Or on Linux/macOS:

```sh
cargo build --release
cp failwire.config.example.json failwire.config.json
DEEPSEEK_API_KEY=<redacted> ./target/release/failwire-rs
```

Open http://127.0.0.1:4141 for the dashboard.

## Picking a model

Send any of these as `"model"`:

| Value | Meaning |
|---|---|
| `auto` | First healthy provider in config order |
| `pool:cheap` / `pool:smart` | First healthy provider with that `tier` |
| `deepseek-chat` (any listed model) | Only providers that list that model |

## Failover rules

| Upstream reply | What failwire-rs does |
|---|---|
| 429 rate limit | Cool down for `Retry-After` (or 60 s), try next |
| 401 / 402 / 403 | Bad key or no credit: cool down 1 h, try next |
| 5xx or unreachable | Cool down 30 s, try next |
| Other 4xx (bad request) | Return the error to you; no failover |

Once a provider starts answering (including streams), failwire-rs sticks with it.

## Config fields

`name`, `base_url`, `model` are required. Optional: `models` (extra names it serves),
`tier`, `key_env` (env var holding the key), `price_per_mtok` (`{"input": .., "output": ..}`
USD per million tokens, for the cost column), `disabled`.

Set `"access_token_env"` at the top level to require a bearer <redacted> from clients. failwire-rs
refuses to listen beyond localhost without one.

## Benchmarks

> TO-MEASURE — no numbers here yet. Fill this table in only with results measured
> on your own machine, same providers, same prompts, back to back. Do not trust
> any number that wasn't measured that way.

| Metric | failwire (Python) | failwire-rs (Rust) | How to measure |
|---|---|---|---|
| Idle memory (RSS) | TO-MEASURE | TO-MEASURE | `tasklist` / `ps` while idle on 127.0.0.1:4141 |
| Binary size | TO-MEASURE (interpreter + source) | TO-MEASURE | `ls -lh target/release/failwire-rs` |
| Cold start to first request | TO-MEASURE | TO-MEASURE | `time` from launch to dashboard responding |
| p50 latency, one local Ollama request | TO-MEASURE | TO-MEASURE | 50 identical requests, same model, same prompt |
| Throughput, local Ollama | TO-MEASURE | TO-MEASURE | Requests/second over 60 s, same model |
| p50 latency, one cloud request | TO-MEASURE | TO-MEASURE | 50 identical requests to the same provider |

## Tests

```powershell
cargo test
```
