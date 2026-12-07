# Design

## Context

See `proposal.md` for motivation. Today, `crates/gateway/src/proxy.rs` streams raw `Bytes` chunks from `llama-server` (`POST /v1/chat/completions` and `POST /v1/messages`) over an `mpsc::channel` and invokes `record_usage_async` with `prompt_tokens = 0` and `completion_tokens = 0` whenever `is_streaming` is `true`. Meanwhile, `packages/db/src/schema.ts` stores `prompt_tokens`, `completion_tokens`, `cold_start_ms`, and `total_latency_ms` in `usage_events`, and `apps/control-plane/src/app.ts` exposes an unfiltered `GET /api/v1/usage` returning the latest 50 rows. All new components must remain lightweight and testable offline against `aws/aws-emulator` and local Metal/CUDA workers.

## Goals / Non-Goals

**Goals:**
- Capture exact `promptTokens`, `completionTokens`, and `ttftMs` on both cold-start and warm SSE streams without delaying chunk delivery or breaking client SSE parsers.
- Attribute multi-turn harness usage accurately per benchmark run or task without modifying external CLI binaries (`opencode`, `pi`, `fx`).
- Provide a single Bun workspace package (`packages/bench`) capable of both fast 100% offline compiler/test-graded runs (`local-polyglot`) and official `SWE-bench` JSONL + Docker container runs (`swebench`).

**Non-Goals:**
- Changing worker-side `llama-server` or `mistral.rs` flags.
- Building a web UI for benchmark visualization (`scorecard.json` and `scorecard.md` cover CLI and CI workflows).

## Decisions

### 1. Streaming `SseUsageObserver` + Conditional `include_usage` Injection in `crates/gateway`

- **Choice**:
  1. When `upstream_path == "/v1/chat/completions"` and `is_streaming == true`, if `payload["stream_options"]["include_usage"]` is absent, mutate the upstream JSON payload to set `"stream_options": { "include_usage": true }` before forwarding to the worker (`llama-server` then emits a trailing `usage` chunk before `[DONE]`).
  2. Pass each upstream `Bytes` chunk immediately to the client `tx` channel while feeding a lightweight `SseUsageObserver` state machine that retains only trailing bytes after the last `\n` (handling arbitrary TCP chunk splits across `data:` lines).
  3. On the first `data:` JSON event containing a non-empty content delta, reasoning delta, or tool-call delta (or `content_block_start`/`content_block_delta` on `/v1/messages`), record `ttft_ms = request_start.elapsed().as_millis()`.
  4. Extract `usage.prompt_tokens` + `usage.completion_tokens` (OpenAI) or `message.usage.input_tokens` (`message_start`) + `usage.output_tokens` (`message_delta`) (Anthropic) and send them with `ttftMs` to `POST /internal/usage` when the stream closes.
- **Alternatives considered**:
  - *Estimating tokens in the gateway with a tokenizer*: Rejected — adds heavy tokenizer vocabulary dependencies per model family and diverges from exact engine KV accounting.
  - *Buffering the SSE stream before parsing*: Rejected — breaks real-time token streaming and TTFT behavior.

### 2. Per-Run Scoped API Key Attribution (`GET /api/v1/usage?apiKeyId=...`)

- **Choice**: Each benchmark run (or per-instance isolation mode) issues a dedicated `ngpu_sk_...` key via `POST /api/v1/keys` (which returns `id` alongside `rawKey`) and queries `GET /api/v1/usage?apiKeyId=<id>&limit=500` after execution to aggregate exact Gateway token counts, `ttftMs`, and `coldStartMs`.
- **Alternatives considered**:
  - *Reading harness stdout logs for token counts*: Rejected — external CLI harnesses format or omit token summaries inconsistently, and never know Gateway `coldStartMs`.

### 3. Pluggable Harness Adapters & Dual-Suite Runner in `packages/bench`

- **Choice**: Implement `@neargpu/bench` (`packages/bench/src/cli.ts`) around two clean interfaces:
  - `HarnessAdapter`:
    - `agent-loop`: Built-in zero-dependency OpenAI tool-calling loop (`list_files`, `read_file`, `write_file`, `edit_file`) talking directly to `${gatewayUrl}/v1/chat/completions` (`stream: true`) with bounded `maxTurns` — guarantees deterministic offline verification even on machines without external harness CLIs installed.
    - `opencode`, `pi`, `fx`: Subprocess adapters writing isolated temporary config files (`opencode.json`, `models.json`, `settings.json`) pointing at `${gatewayUrl}/v1` with `NGPU_API_KEY` and enforcing per-task wall-clock timeouts.
  - `BenchmarkSuite`:
    - `local-polyglot`: Self-contained fixtures under `packages/bench/fixtures/polyglot/` (e.g., TypeScript bugfix verified by `bun test` and Rust bugfix verified by `rustc --test`) initialized as ephemeral git repos in `$TMPDIR` so `git diff` yields clean unified patches.
    - `swebench`: Reads JSONL instances (`instance_id`, `repo`, `base_commit`, `problem_statement`, `test_patch`, `FAIL_TO_PASS`, `PASS_TO_PASS`), checks out cached git repos at `base_commit`, writes SWE-bench-compliant `predictions.jsonl`, and when `--docker-eval` is passed, executes `docker run --rm --network none` against the instance's evaluation image to apply `model_patch` + `test_patch` and check test exit status / output markers.
- **Alternatives considered**:
  - *Wrapping an external `swebench` CLI*: Rejected — adds external host tooling setup instead of self-contained Bun execution. Emitting standard `predictions.jsonl` preserves 100% interoperability if an external evaluator ever consumes the output, while `--docker-eval` runs native container grading directly from Bun.

## Risks / Trade-offs

- **[Risk] TCP chunk boundaries split an SSE `data: {...}` line mid-JSON** → **Mitigation**: `SseUsageObserver` appends incoming bytes to a small rolling line buffer (`<= 64 KiB` cap per line) and only parses complete `\n`-terminated lines, covered by dedicated Rust unit tests with split chunks.
- **[Risk] External harness CLI hangs waiting for interactive confirmation** → **Mitigation**: All subprocess adapters run in non-interactive mode (`opencode run`, `pi -p`, `stdin: "ignore"`) with a configurable `--timeout-sec` watchdog that kills the subprocess and classifies the task as `timeout`.
- **[Risk] Existing PGlite or Neon databases lack `ttft_ms` on `usage_events`** → **Mitigation**: `packages/db/src/migrate.ts` includes `ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "ttft_ms" integer NOT NULL DEFAULT 0;` alongside `CREATE TABLE IF NOT EXISTS`.

## Migration Plan

1. Deploy Control Plane (`packages/db` + `apps/control-plane`): `ALTER TABLE ... ADD COLUMN IF NOT EXISTS "ttft_ms"` runs idempotently; `POST /internal/usage` treats `ttftMs` as optional (`default 0`) so existing Gateways remain compatible during rolling upgrades.
2. Deploy Rust Gateway (`crates/gateway`): begins populating `promptTokens`, `completionTokens`, and `ttftMs` for SSE requests.
3. Run `bun run bench --suite local-polyglot` offline or `--suite swebench` against local/cloud deployments.
