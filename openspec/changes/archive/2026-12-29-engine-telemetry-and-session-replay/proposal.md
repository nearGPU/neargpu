# Proposal

## Why

With `llama-server`, `splash`, `mlx`, and `mistral-rs` all available behind the scale-to-zero Gateway, two observability and evaluation gaps from the engine integration audit still prevent direct, apples-to-apples engine comparisons from platform telemetry:
1. **Incomplete Usage Telemetry (`usage_events`, Gateway & CLI)**: Usage records currently store only `promptTokens`, `completionTokens`, `ttftMs`, `coldStartMs`, and `totalLatencyMs`—omitting cached prompt tokens (`cachedTokens`), prompt prefill and token generation speeds (`promptTokPerSec`, `generationTokPerSec`), provider attribution (`providerId`), and the serving engine (`engine` and `engineVersion`). In addition, non-streaming requests record `totalLatencyMs` in `ttftMs`, skewing average TTFT whenever streaming and non-streaming calls share an API key or model.
2. **Single-Stream Benchmark Runner & Hardcoded Harness Context Window (`@neargpu/bench`)**: `@neargpu/bench` runs tasks sequentially (`1` stream at a time), omits cached tokens, prompt/generation throughput, warm vs cold TTFT, and catalog `engine`/`engineConfig` metadata from `scorecard.json` and `comparison.json`, and hardcodes a `32768` token context limit when generating `opencode`, `pi`, and `fx` harness configs—preventing 64K–128K multi-turn and concurrent multi-stream (`1`, `2`, `4` streams) prefix-cache comparisons across engines.

## What Changes

- **Gateway Engine, Cached-Token & Throughput Telemetry (`crates/gateway`, `crates/protocol`, `crates/node-agent`)**:
  - Track `engine: EngineKind` on `WarmWorker` and `PersistedWorkerLease` across standby wake, gang wake, cloud node registration, and startup lease re-adoption, and capture optional `engineVersion` from upstream `system_fingerprint` fields or `Server` HTTP headers (forwarded on `HttpResponseHead` for tunnelled workers).
  - Extend `SseUsageObserver` and non-streaming JSON usage parsing in `crates/gateway/src/proxy.rs` to extract `cachedTokens` (OpenAI `usage.prompt_tokens_details.cached_tokens` / `timings.cache_n` and Anthropic `usage.cache_read_input_tokens` / `message.usage.cache_read_input_tokens`) and `promptTokPerSec` / `generationTokPerSec` (preferring engine-reported `timings.prompt_per_second` and `timings.predicted_per_second`, with stream-window fallback computed from upstream dispatch-to-first-delta prefill time and first-delta-to-completion generation time).
  - Record `ttftMs: 0` on non-streaming responses (where headers and body arrive only after full generation completes) so streaming TTFT averages are never polluted by whole-response non-streaming latencies, and include `providerId`, `engine`, `engineVersion`, `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec` on `POST /internal/usage`.
- **Control Plane Ledger Migration, Filtering & Operator CLI Usage Summary (`packages/db`, `apps/control-plane`, `packages/cli`)**:
  - Add idempotent columns (`provider_id`, `engine`, `engine_version`, `cached_tokens`, `prompt_tok_per_sec`, `generation_tok_per_sec`) to `usage_events` in `packages/db/src/{schema,migrate}.ts`.
  - Accept and persist the enriched fields on `POST /internal/usage`, add optional `?engine=<kind>` and `?providerId=<id>` filters on `GET /api/v1/usage`, and update `ngpu usage` (`--engine <kind>`, `--provider <id>`) to summarize cached tokens, cache hit percentage, average warm TTFT, average prompt/generation `tok/s`, and observed engines.
- **Benchmark Scorecard Enrichment, Dynamic Context Window & Multi-Stream Session Replay (`packages/bench`)**:
  - Enrich `TelemetrySummary`, `BenchmarkScorecard`, and `ScorecardComparison` (`scorecard.json`, `scorecard.md`, `comparison.json`, `comparison.md`) with `engine`, `engineVersion`, catalog `engineConfig` snapshot, `cachedTokens`, `cacheHitPct`, `avgWarmTtftMs`, `avgPromptTokPerSec`, and `avgGenerationTokPerSec` (plus deltas in `compareScorecards`).
  - Resolve the target model's configured `engineConfig.contextLength` from `GET /api/v1/models` on the Control Plane (with `--context-length <n>` CLI override and `32768` offline fallback) and pass it into `OpenCodeHarness`, `PiHarness`, and `FxHarness` instead of hardcoding `32768`.
  - Add a deterministic, offline-capable `--suite session-replay` mode (`--streams 1,2,4`, optional `--session <path.json>`) that replays a multi-turn coding-agent conversation (system prompt, tool schemas, and growing multi-turn history exercising prefix KV-cache reuse) across configurable concurrency tiers (`1`, `2`, `4` streams) and emits per-tier cold TTFT, warm TTFT, cached tokens, prompt `tok/s`, per-stream generation `tok/s`, and aggregate cluster `tok/s` in `replay.json` and `scorecard.md`.

## Capabilities

### New Capabilities

_(None — all changes extend existing platform capabilities.)_

### Modified Capabilities

- `inference-gateway`: Extract cached prompt tokens, prompt/generation throughput, serving engine kind/version, and provider ID from streamed and non-streaming upstream responses, keep `ttftMs` strictly for streamed first-delta latency (`0` on non-streaming responses), and post the enriched payload to `/internal/usage`.
- `control-plane`: Persist `providerId`, `engine`, `engineVersion`, `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec` on `usage_events` via idempotent DDL migrations, and support `?engine=` and `?providerId=` filters on `GET /api/v1/usage`.
- `operator-cli`: Support `--engine` and `--provider` filters on `ngpu usage` and display cached tokens, prompt/generation `tok/s`, and engine attribution in human and `--json` outputs.
- `agentic-benchmarking`: Include engine metadata, cached tokens, warm TTFT, and prompt/generation `tok/s` in benchmark scorecards and comparisons, configure external CLI harnesses with the model's catalog `contextLength`, and support multi-stream recorded-session replay (`--suite session-replay --streams <tiers>`).

## Impact

- **Database & Control Plane (`packages/db`, `apps/control-plane`)**: Adds additive columns with safe defaults (`0` / `NULL`) to `usage_events` in `BOOTSTRAP_DDL` so existing local PGlite and cloud PostgreSQL databases upgrade seamlessly on boot.
- **Protocol, Worker Tunnel & Gateway (`crates/protocol`, `crates/node-agent`, `crates/gateway`)**: Adds optional `server` header forwarding on `NodeToGatewayFrame::HttpResponseHead` (`#[serde(default)]` backwards-compatible), `engine: Option<EngineKind>` on `PersistedWorkerLease` / `WarmWorker`, and cached-token + timing extraction in `SseUsageObserver` and non-streaming proxy handlers.
- **CLI, Benchmark Runner & Docs (`packages/cli`, `packages/bench`, `docs/api-reference.md`, `docs/benchmarks.md`, `scripts/e2e-offline.ts`)**: Adds `ngpu usage` filters and throughput summary, `@neargpu/bench` `--suite session-replay` / `--streams` / `--session` / `--context-length` flags, reference documentation updates, and offline unit + E2E verification.
