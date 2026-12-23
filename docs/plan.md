# Architecture Plan

## 1. Coding CLI Comparison

- OpenCode: Native custom OpenAI-compatible provider via opencode.json (baseURL, apiKey, custom model IDs). Supports streaming and tool calling over /v1/chat/completions.
- Claude Code: Uses Anthropic /v1/messages via ANTHROPIC_BASE_URL and ANTHROPIC_AUTH_TOKEN. Needs Anthropic-to-OpenAI translation or native /v1/messages forwarding.
- Codex CLI: Uses ~/.codex/config.toml (base_url). Primarily targets OpenAI Responses API.
- Copilot CLI: Supports BYOK via COPILOT_OFFLINE=true, COPILOT_PROVIDER_BASE_URL, COPILOT_MODEL, COPILOT_PROVIDER_API_KEY.

Recommendation: OpenCode. It natively supports OpenAI /v1/chat/completions, streaming, tool calling, and custom model names with one config file.

## 2. Router Comparison

- LiteLLM: Supports many providers and key rotation, but adds a large dependency tree and extra config overhead. Customizing api-keys/<website>.txt loading and exact cooldown rules takes extra glue code.
- Custom Rust router: Single static binary named nika using stable Rust (tokio, axum, reqwest with rustls, serde, serde_json, toml). Reads api-keys/<website>.txt directly, binds to 127.0.0.1 only, and gives full control over model mapping, fallback, pause timers, and safe status output.

Recommendation: Custom Rust router. Fast, single binary, easy to test with cargo test and a local fake provider.

## 3. Design Overview

- Local proxy binds to 127.0.0.1:8787 (configurable in config.toml).
- Config file (config.toml) defines providers, key files (api-keys/<website>.txt), and a model map from client model names to provider model IDs.
- Only models that passed the tool calling test are mapped (currently Inferway qwen/qwen4-35b-a3b-uncensored).
- Endpoints:
  - GET /v1/models: returns only the mapped client model names.
  - POST /v1/chat/completions: forwards chat, streaming, and tool calling requests.
  - GET /status: shows provider and key status (active, paused, disabled, reset time) without showing keys.
- Error and rotation rules:
  - 401: disable key and show in /status.
  - 402 and 429: pause key until reset time, try next allowed key or next site.
  - 403: inspect error body; pause only if about key or quota.
  - 5xx and timeout: try next site; do not pause key on first failure.
  - 400: return error directly; do not rotate.
  - Streaming: switch keys only before the first byte reaches the client.
  - All keys paused: return 429 with the next reset time.
  - Do not rotate between keys of one site if its rules disallow multiple keys.
- Privacy: never log keys or request bodies.
- Phase 4: smallest working version with one key per site, cargo test with a fake provider, and real OpenCode test (read file, edit file, run command).
