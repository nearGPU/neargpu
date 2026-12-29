# Tasks

## 1. Control Plane Usage Schema, Query Filters & Operator CLI Throughput Summary

- [x] 1.1 Add idempotent `provider_id`, `engine`, `engine_version`, `cached_tokens`, `prompt_tok_per_sec`, and `generation_tok_per_sec` columns to `usage_events` in `packages/db/src/{schema,migrate}.ts`, accept them on `POST /internal/usage` and add `?engine=` and `?providerId=` filters on `GET /api/v1/usage` in `apps/control-plane/src/app.ts`, update `ngpu usage` (`--engine`, `--provider`, cached tokens, cache hit ratio, streaming-only TTFT average, and prompt/generation `tok/s`) in `packages/cli/src/cli.ts`, add tests in `apps/control-plane/src/control-plane.test.ts` and `packages/cli/src/cli.test.ts`, and document the updated endpoints and CLI flags in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Gateway & Tunnel Engine, Cached-Token & Throughput Attribution

- [ ] 2.1 Add optional `server` header forwarding on `NodeToGatewayFrame::HttpResponseHead` (`crates/protocol/src/lib.rs`, `crates/node-agent/src/tunnel.rs`) and `engine` on `PersistedWorkerLease` / `WarmWorker` (`crates/gateway/src/coordinator.rs`), extract `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, and `engineVersion` across streamed and non-streaming `/v1/chat/completions` and `/v1/messages` responses (with `ttftMs: 0` on non-streaming responses) in `crates/gateway/src/{proxy,tunnel}.rs`, add Rust unit and HTTP tests in `crates/protocol` and `crates/gateway`, and update `docs/api-reference.md`, verifying `bun run check` passes

## 3. Benchmark Scorecard Enrichment, Dynamic Context Window & Multi-Stream Session Replay

- [ ] 3.1 Resolve catalog `engine` and `engineConfig` (`contextLength` with `--context-length` override and `32768` fallback) for `opencode`, `pi`, and `fx` in `packages/bench/src/harnesses.ts`, enrich `TelemetrySummary`, `BenchmarkScorecard`, and `ScorecardComparison` in `packages/bench/src/{types,scorecard,compare}.ts`, implement `--suite session-replay` (`--streams <csv>`, `--session <path>`) in `packages/bench/src/{replay,runner,cli}.ts`, add offline tests in `packages/bench/src/`, and document the new flags and `session-replay` workflow in `docs/benchmarks.md`, verifying `bun run check` passes

## 4. Offline End-to-End Telemetry & Multi-Stream Replay Verification

- [ ] 4.1 Extend `scripts/e2e-offline.ts` to assert `engine`, `providerId`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, and `ttftMs === 0` (non-streaming) across offline `llama-server` and `splash` stages and run an offline multi-stream `session-replay` check, verifying `bun run check` and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications into `openspec/specs/`, run `openspec validate --specs --strict`, and archive `engine-telemetry-and-session-replay` once all atomic task commits are reviewed and verified.
