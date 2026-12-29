# Design

## Context

See `proposal.md` for motivation. Across `crates/gateway`, `apps/control-plane`, `packages/db`, `packages/cli`, and `packages/bench`, usage telemetry currently tracks only token totals and three latency integers (`ttftMs`, `coldStartMs`, `totalLatencyMs`), while `@neargpu/bench` executes single-stream coding tasks sequentially with hardcoded `32768` external-harness context limits. All additions must remain backwards-compatible with persisted PGlite/PostgreSQL tables, wire-compatible over `/internal/tunnel`, and 100% testable offline without external network access.

## Goals / Non-Goals

**Goals:**
- Attribute every `usage_events` row with `providerId`, `engine`, optional `engineVersion`, `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec` across OpenAI `/v1/chat/completions` and Anthropic `/v1/messages` (streaming and non-streaming).
- Keep `ttftMs` strictly meaningful for streamed responses (`0` on non-streaming responses) and expose warm TTFT separately from cold-start load times in CLI and benchmark summaries.
- Propagate each model's catalog `contextLength` into external CLI harness configs (`opencode`, `pi`, `fx`) and add a multi-stream recorded-session replay suite (`--suite session-replay --streams 1,2,4`) to `@neargpu/bench`.

**Non-Goals:**
- Changing promotion-gate pass/fail semantics away from accuracy (`% Resolved`) by default: throughput and cached-token deltas are reported alongside `% Resolved` in `comparison.json`/`comparison.md` without failing accuracy-preserving candidates unless accuracy drops past `--max-regression-pct`.
- Adding extra blocking `/version` or `/props` HTTP probes on the worker cold-start path.

## Decisions

### 1. Zero-Probe Engine & Build Attribution
- **Choice**: Carry `engine: Option<EngineKind>` on `WarmWorker` (from `topo.model.engine` on standby/gang wake, `pending.bootstrap.engine` on `register_node`, and `PersistedWorkerLease` / topology lookup on startup re-adoption) and `provider_id` from `lease.worker.provider_record.id`. Extract `engineVersion` opportunistically from upstream JSON/SSE `"system_fingerprint"` (where `llama-server` reports its build tag, such as `b13597-...`) or the upstream HTTP `Server` header (forwarded on `NodeToGatewayFrame::HttpResponseHead` via an optional `#[serde(default)]` `server` field).
- **Alternatives considered**: Running `<engine_bin> --version` on every cold start was rejected because it adds subprocess startup overhead on the critical cold-start path and varies across custom Python/wrapper binaries.

### 2. Hybrid Engine-Reported + Stream-Window Throughput & Cached-Token Extraction
- **Choice**:
  - Parse `cachedTokens` from OpenAI `/usage/prompt_tokens_details/cached_tokens` or `/timings/cache_n`, and from Anthropic `/message/usage/cache_read_input_tokens` or `/usage/cache_read_input_tokens`.
  - Parse `promptTokPerSec` and `generationTokPerSec` first from engine-reported timings (`/timings/prompt_per_second` and `/timings/predicted_per_second`, or `/usage/prompt_tokens_per_second` and `/usage/generation_tokens_per_second`).
  - When an engine (`splash`, `mlx`, `mistral-rs`, or standard OpenAI SSE chunks without `timings`) omits explicit tok/s fields on a streamed response, measure `upstream_start = Instant::now()` right before `dispatch_upstream_request` (after any cold-start wait): compute fallback `promptTokPerSec` from uncached prompt tokens (`promptTokens.saturating_sub(cachedTokens)`, or `promptTokens` if all cached) divided by `upstream_ttft_sec`, and fallback `generationTokPerSec` from `(completionTokens - 1)` divided by `(upstream_total_sec - upstream_ttft_sec)` whenever `completionTokens > 1` and the generation interval is positive.
  - Emit `ttftMs: 0` on non-streaming responses (`stream: false`), while keeping `ttftMs` on streaming responses as client-elapsed ms to first token/tool delta and deriving warm TTFT in summaries via `ttftMs - coldStartMs` (or warm-only events).
- **Rationale**: Combines exact kernel timings from `llama-server` with universal stream-timed throughput for engines that only emit standard OpenAI/Anthropic `usage` objects.

### 3. Additive Idempotent `usage_events` Schema Evolution
- **Choice**: Add `provider_id text`, `engine text`, `engine_version text`, `cached_tokens integer NOT NULL DEFAULT 0`, `prompt_tok_per_sec double precision NOT NULL DEFAULT 0`, and `generation_tok_per_sec double precision NOT NULL DEFAULT 0` to `usage_events` in `packages/db/src/schema.ts` and `ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS ...` in `packages/db/src/migrate.ts`.
- **Rationale**: Preserves existing local PGlite `.data/control-plane-db` directories and hosted Neon databases without manual migrations, while keeping numeric fields non-null (`0` when unreported; averages filter `> 0`).

### 4. Catalog-Driven Context Window & Multi-Stream `session-replay` Suite in `@neargpu/bench`
- **Choice**:
  - Fetch `GET /api/v1/models` at the start of `runBenchmark` to snapshot `{ engine, engineConfig }` for `baseModelId` (falling back gracefully when offline mocks omit `/api/v1/models`), resolve `contextLength = opts.contextLength ?? model.engineConfig.contextLength ?? 32768`, record `engine` and `engineConfig` on `BenchmarkScorecard`, and write `contextLength` into `opencode.json`, `pi` `models.json`, and `fx` `settings.json`.
  - Add `--suite session-replay` (`packages/bench/src/replay.ts`) accepting `--streams <csv>` (default `1,2,4`) and optional `--session <path.json>` (defaulting to a built-in 3-turn coding-agent conversation with realistic tool schemas and growing assistant/tool context). For each stream count `k` in `--streams`, run `k` concurrent multi-turn SSE sessions against `POST /v1/chat/completions`, attributing each turn's TTFT, cached tokens, and token throughput, and emit both `replay.json` (per-tier `coldTtftMs`, `avgWarmTtftMs`, `p50WarmTtftMs`, `cachedTokens`, `cacheHitPct`, `avgPromptTokPerSec`, `avgGenerationTokPerSec`, and `clusterGenerationTokPerSec`) and `scorecard.json`/`scorecard.md` (`resolved` when all turns across all tiers complete cleanly).
- **Rationale**: Directly exercises single-stream vs 2-stream vs 4-stream batching (`--decode-gap` / multi-slot KV cache contention) and multi-turn prefix reuse using the exact same runner, scoped-key flow, and comparison artifacts as coding suites.

## Risks / Trade-offs

- **[All-cached prompt prefill fallback `promptTokPerSec`]** → When `cachedTokens == promptTokens` and the engine does not emit `/timings/prompt_per_second`, zero new prompt tokens were evaluated; leave fallback `promptTokPerSec` at `0` rather than dividing `promptTokens` by cache-lookup latency, so cached lookup time does not masquerade as prefill compute speed.
- **[`ttftMs: 0` on non-streaming rows in averages]** → Both `ngpu usage` (`packages/cli/src/cli.ts`) and `fetchControlPlaneTelemetry` (`packages/bench/src/scorecard.ts`) will average `ttftMs` strictly over rows with `ttftMs > 0` so non-streaming requests neither inflate nor zero-dilute streaming TTFT averages.
