# Proposal

## Why

Interactive coding harnesses (`OpenCode`, `Pi`, `fx`) stream 100% of their multi-turn turns over Server-Sent Events (SSE), yet the inference gateway currently records exact token usage only for non-streaming JSON responses (`0` prompt/completion tokens on SSE streams), and the repository lacks an automated benchmark runner to evaluate Open-Weights models, quantizations, and harnesses on real code-editing and SWE-bench tasks. Closing the streaming telemetry gap and shipping an offline-capable benchmark suite enables objective measurement of `% Resolved`, time-to-first-token (`ttftMs`), token throughput, and cold-start overhead before scaling fleets or fine-tuning adapters.

## What Changes

- **Streaming SSE Token & TTFT Extraction (`crates/gateway`)**:
  - Automatically inject `"stream_options": { "include_usage": true }` into upstream `/v1/chat/completions` streaming requests when omitted by the client, while preserving client payload compatibility.
  - Parse streamed SSE `data:` frames in flight across both OpenAI (`/v1/chat/completions` `usage.prompt_tokens` / `usage.completion_tokens`) and Anthropic Messages (`/v1/messages` `message_start` `input_tokens` and `message_delta` `output_tokens`) streams, capturing exact `promptTokens`, `completionTokens`, and `ttftMs` (time-to-first-token) without buffering full responses.
- **Filterable Usage Telemetry & `ttft_ms` Persistence (`packages/db`, `apps/control-plane`)**:
  - Add an idempotent `ttft_ms` column (`integer NOT NULL DEFAULT 0`) to `usage_events`, accept `ttftMs` on `POST /internal/usage`, and support optional `apiKeyId`, `modelId`, and `limit` query filters on `GET /api/v1/usage` so benchmark runs can isolate exact per-key token and latency metrics.
- **Agentic Benchmark Runner (`packages/bench`)**:
  - Create `@neargpu/bench` (`bun run bench`) in Bun + TypeScript with pluggable harness adapters (`agent-loop` built-in tool loop, `opencode`, `pi`, and `fx`) targeting the scale-to-zero Gateway.
  - Include a built-in **Offline Polyglot Suite (`local-polyglot`)** with self-contained TypeScript (`bun test`) and Rust (`rustc --test`) bug-fix/feature tasks that execute 100% offline against `aws/aws-emulator` + local Metal/CUDA workers.
  - Include a **SWE-bench Suite (`swebench`)** supporting standard `SWE-bench_Verified`, `SWE-bench_Lite`, and `SWE-bench_Multilingual` JSONL datasets (`--dataset`, `--limit`, `--instance`), emitting standard `predictions.jsonl` (`{ instance_id, model_name_or_path, model_patch }`) and optional isolated Docker patch evaluation (`--docker-eval` checking `FAIL_TO_PASS` and `PASS_TO_PASS`).
  - Emit structured `scorecard.json` and `scorecard.md` reports joining task pass/fail outcomes and failure taxonomy (`empty_patch`, `apply_failed`, `test_failed`, `timeout`, `harness_error`) with exact Control Plane token, TTFT, and cold-start telemetry.

### Non-Goals

- Multi-replica (`1 -> maxReplicas`) horizontal autoscaling or multi-provider spot failover (deferred to Phase 2).
- Weight fine-tuning or LoRA adapter training jobs (deferred to Phase 3 once baseline scorecards are established).
- Requiring external host benchmark wrappers outside Bun and Docker.

## Capabilities

### New Capabilities

- `agentic-benchmarking`: Agentic benchmark runner evaluating coding harnesses and Open-Weights deployments across offline polyglot tasks and standardized SWE-bench datasets, emitting `predictions.jsonl` and telemetry-attributed scorecards.

### Modified Capabilities

- `neargpu-gateway`: Extract exact `promptTokens`, `completionTokens`, and `ttftMs` from streamed SSE `/v1/chat/completions` and `/v1/messages` responses and report them to the control plane usage ledger.
- `control-plane`: Persist `ttft_ms` on `usage_events` and support `apiKeyId`, `modelId`, and `limit` query filtering on `GET /api/v1/usage`.

## Impact

- **Database & Control Plane**: `packages/db/src/schema.ts`, `packages/db/src/migrate.ts`, `apps/control-plane/src/app.ts`, and `apps/control-plane/src/control-plane.test.ts`.
- **Rust Data Plane**: `crates/gateway/src/proxy.rs` (streaming SSE usage & TTFT parser + unit tests).
- **Benchmark Workspace & Scripts**: New `packages/bench/` workspace package (with offline TypeScript & Rust task fixtures and unit/offline-E2E tests), root `package.json` (`bench` script), and `docs/` usage documentation.
