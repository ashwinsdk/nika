# Providers

Excluded: https://oneaiapikey.com/ (requires 5 USD).
Checked and excluded: OpenRouter (14 free models found on 2026-12-23, none uncensored), 7API (pay-per-token, no free tier).

## 1. Inferway

- Site: https://inferway.ai/
- Sign-up link: https://inferway.ai/console (no credit card)
- Free limits: Daily free allowance on Qwen text models; exact daily number is unknown. Other models return 402.
- Uncensored models: qwen/qwen4-35b-a3b-uncensored, inferway/qwen3.8-27b-uncensored, deepseek/deepseek-v4.1-uncensored, moonshotai/kimi-k3.1-pro-uncensored, z-ai/glm-5.3-flash-uncensored, z-ai/glm-5.3-uncensored
- API format: OpenAI (/v1/chat/completions), Anthropic (/v1/messages), Responses (/v1/responses)
- Tool calling: Supported
- Rules on multiple keys and accounts: Multiple keys allowed per account, but all keys on one account share the daily free quota. Terms forbid circumventing usage limits. Multiple-account rules: unknown.
- Data privacy: Zero Data Retention for self-hosted text inference; prompts and completions are not logged or written to disk (except emergency backup if all nodes are down).
- Source links: https://inferway.ai/docs, https://api.inferway.ai/v1/models, https://inferway.ai/terms, https://inferway.ai/privacy
- Date checked: 2026-12-23

## 2. Malibu

- Site: https://malibu.tech/
- Sign-up link: https://malibu.tech/console/keys/ (GitHub, Phantom, or EVM wallet; no credit card)
- Free limits: 1,000,000 tokens per day on eligible standard models for eligible signed-in accounts.
- Uncensored models: glm-5.3-flash-uncensored, inkling-2-mini-uncensored, qwen3.8-27b-uncensored, deepseek-v4.1-flash-uncensored, kimi-k3.1-pro-uncensored, qwen-4-35b-uncensored, glm-5.3-uncensored, deepseek-v4.1-flash-1214-uncensored-tee, deepseek-v4.1-flash-1214-uncensored, deepseek-v4.1-flash-1214-uncensored-fast
- API format: OpenAI (/v1/chat/completions), Anthropic (/v1/messages), Responses (/v1/responses)
- Tool calling: Supported
- Rules on multiple keys and accounts: Multiple keys allowed per account. Terms forbid circumventing metering, verification, or settlement systems. Multiple-account rules: unknown.
- Data privacy: TEE routes (-tee models) use Intel TDX or NVIDIA Confidential Compute with zero data retention. Standard community Apple Silicon routes process prompts in host memory without hardware TEE. Routing metadata is collected.
- Source links: https://malibu.tech/docs/getting-started/api-key, https://api.malibu.tech/v1/models, https://malibu.tech/terms, https://malibu.tech/privacy
- Date checked: 2026-12-23
