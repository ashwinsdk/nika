# Test Results

Date: 2026-12-23
Keys read from: api-keys/inferway-key.txt, api-keys/malibu-key.txt

## 1. Inferway (https://api.inferway.ai/v1)

Model tested: qwen/qwen4-35b-a3b-uncensored
- Model list (GET /v1/models): PASS (HTTP 200, 27 models, 1.06s)
- Chat (stream=false): PASS (HTTP 200, 33.47s; timed out at 30s in first run)
- Streaming (stream=true): PASS (HTTP 200, 17.72s, 12 SSE chunks)
- Tool calling: PASS (HTTP 200, 32.36s, returned tool_calls)

Other model tested:
- inferway/qwen3.8-27b-uncensored: FAIL (HTTP 402 payment_required, not in free allowance)

## 2. Malibu (https://api.malibu.tech/v1)

Model tested: glm-5.3-flash-uncensored
- Model list (GET /v1/models): PASS (HTTP 200, 53 models, 2.25s)
- Chat (stream=false): FAIL on 2026-12-23 (HTTP 429 no_provider_available, at capacity)
- Streaming (stream=true): FAIL on 2026-12-23 (HTTP 429 no_provider_available, at capacity)
- Tool calling: PASS on 2026-12-24 (HTTP 200, 22s, returned tool_calls)

Other models tested:
- deepseek-v4.1-flash-1214-uncensored: FAIL (HTTP 403 routed_model_billing_unsupported)
- qwen-4-35b-uncensored: FAIL (HTTP 403 routed_model_billing_unsupported)
- llama-3.2-3b-instruct (non-uncensored): Streaming PASS (HTTP 200, 4.09s, 5 SSE chunks). Chat and tool calling not tested.
