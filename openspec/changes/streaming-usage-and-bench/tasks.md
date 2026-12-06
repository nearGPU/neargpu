# Tasks

## 1. Control Plane `ttft_ms` Persistence & Filterable Usage API

- [ ] 1.1 Add idempotent `ttft_ms` column to `usage_events` (`packages/db/src/schema.ts`, `packages/db/src/migrate.ts`), accept `ttftMs` on `POST /internal/usage`, support `apiKeyId`, `modelId`, and `limit` query filters on `GET /api/v1/usage` (`apps/control-plane/src/app.ts`), update `docs/api-reference.md`, and verify tests pass via `bun test` and `bun run typecheck`

## 2. Gateway Streaming SSE Token & TTFT Telemetry

- [ ] 2.1 Implement `SseUsageObserver` and conditional `stream_options.include_usage` injection for `/v1/chat/completions` and `/v1/messages` SSE streams in `crates/gateway/src/proxy.rs`, report `promptTokens`, `completionTokens`, and `ttftMs` to `/internal/usage`, and verify split-chunk OpenAI and Anthropic SSE unit tests pass via `cargo test --workspace --offline`

## 3. Agentic Benchmark Runner (`packages/bench`)

- [ ] 3.1 Create `@neargpu/bench` (`packages/bench`) with `HarnessAdapter` drivers (`agent-loop`, `opencode`, `pi`, `fx`), isolated git workspace materialization, and the `local-polyglot` offline TypeScript (`bun test`) and Rust (`rustc --test`) fixture suite and grader, verifying unit tests pass via `bun test` and `bun run typecheck`
- [ ] 3.2 Add the `swebench` suite (`--dataset`, `--limit`, `--instance`), `predictions.jsonl` writer, optional `--docker-eval` offline container grader (`FAIL_TO_PASS` / `PASS_TO_PASS`), Control Plane usage-attributed `scorecard.json` / `scorecard.md` generator, root `package.json` `bench` script, and `docs/benchmarks.md` (linked from `README.md`), verifying unit tests pass via `bun test` and `bun run typecheck`

## 4. Offline End-to-End Integration Verification

- [ ] 4.1 Extend `scripts/e2e-offline.ts` to assert non-zero streamed `promptTokens`, `completionTokens`, and `ttftMs` in Control Plane usage telemetry and execute an offline `local-polyglot` benchmark run against `aws/aws-emulator` and local Metal `Qwen3-4B`, verifying `bun test`, `cargo test --workspace --offline`, and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `streaming-usage-and-bench` once all atomic task commits are reviewed and verified.
