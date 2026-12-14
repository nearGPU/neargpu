# Design

## Context

See `proposal.md` for motivation and `specs/*/spec.md` for behavioral contracts. Currently:
- `ModelEngineConfig` (`packages/db/src/schema.ts`, `crates/protocol/src/lib.rs`) only configures `contextLength`, `toolCallGrammar`, `cacheReuseTokens`, and untyped `extraArgs`, and `LlamaServerBackend::start` (`crates/node-agent/src/engine.rs`) only mounts a single base `.gguf` (`-m`).
- Inspection of the installed `llama.cpp` suite (`/opt/homebrew/bin/llama-server`, `llama-imatrix`, `llama-quantize`, `llama-finetune`) confirms:
  - Legacy `--draft-max` / `--draft-min` flags were removed in modern `llama.cpp` in favor of `--spec-type <mode>` paired with `--spec-ngram-mod-n-min` / `--spec-ngram-mod-n-max` / `--spec-ngram-mod-n-match` (for zero-draft `ngram-mod`) and `--spec-draft-model` / `--spec-draft-n-max` / `--spec-draft-n-min` (for draft-model decoding).
  - `--lora-scaled FNAME:SCALE,...` loads one or multiple LoRA `.gguf` adapters with explicit per-adapter floating-point scale factors in a single flag.
  - `llama-imatrix` (`-m <base.gguf> -f <corpus.txt> -o <imatrix.gguf> --chunks <N>`) and `llama-quantize` (`--allow-requantize --imatrix <imatrix.gguf> <base.gguf> <out.gguf> <TYPE>`) run natively on Apple Silicon Metal and CUDA Linux without external runtimes.

## Goals / Non-Goals

**Goals:**
- Provide first-class, validated speculative decoding (`ngram-mod`, `ngram-simple`, `ngram-cache`, `draft-simple`, `draft-eagle3`) and S3-backed LoRA adapter mounting across both ephemeral workers and `standby` reverse-WebSocket nodes.
- Support self-contained one-shot `imatrix-quantize` and `finetune` adaptation jobs (`neargpu-node-agent run-job`) backed by concurrent 16 MiB S3/R2 shard sync and `adaptation_jobs` tracking in PostgreSQL.
- Prevent accuracy degradation by gating candidate quantizations, fine-tuned weights, LoRA deployments, and speculative decoding settings on `@neargpu/bench` baseline-vs-candidate scorecard comparisons.

**Non-Goals:**
- Multi-node distributed pre-training or full-parameter training across GPU clusters.
- Requiring external training frameworks on the Control Plane or Gateway hosts.

## Decisions

### 1. Validated Speculative Decoding Schema & Flag Translation

- **Choice**:
  - Add optional `speculativeDecoding?: SpeculativeDecodingConfig` to `ModelEngineConfig` (`#[serde(default)]` in Rust):
    - `mode`: `"ngram-mod" | "ngram-simple" | "ngram-cache" | "draft-simple" | "draft-eagle3"`
    - `nMin?: number`, `nMax?: number`, `nMatch?: number`
    - `draftModelS3Uri?: string`
  - When `draftModelS3Uri` is present, `neargpu-node-agent` pulls/verifies the draft `.gguf` via `s3_sync::ensure_weights_from_s3` before invoking `EngineBackend::start`.
  - Add a pure `build_llama_server_args(...) -> Vec<OsString>` builder in `crates/node-agent/src/engine.rs` translating `ngram-mod` into `--spec-type ngram-mod` + `--spec-ngram-mod-n-min` / `--spec-ngram-mod-n-max` / `--spec-ngram-mod-n-match`, `ngram-simple` into `--spec-type ngram-simple` + `--spec-ngram-simple-size-n` / `--spec-ngram-simple-size-m`, and `draft-*` into `--spec-type <mode> --spec-draft-model <local_draft_path>` + `--spec-draft-n-max` / `--spec-draft-n-min`.
- **Alternatives considered**:
  - *Relying only on raw `extraArgs`*: Rejected — `extraArgs` cannot trigger `s3_sync` for `draftModelS3Uri`, offers no validation against removed `llama.cpp` flags like `--draft-max`, and is opaque to catalog queries.

### 2. S3-Backed LoRA Adapter Catalog & Deployment Bindings

- **Choice**:
  - Create `lora_adapters` table (`id`, `name`, `base_model_id`, `s3_uri`, `default_scale` stored as `double precision` / `real` or JSON number, `created_at`) and add `lora_adapters: jsonb` (`Array<{ id: string; scale?: number }>`, default `[]`) to `deployments` via idempotent `CREATE TABLE IF NOT EXISTS` and `ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS` in `packages/db/src/migrate.ts`.
  - On `GET /internal/deployments/:modelId`, resolve each `{ id, scale }` in `deployment.loraAdapters` against `lora_adapters`, returning `loraAdapters: Array<{ id, s3Uri, scale }>` (`scale ?? adapter.defaultScale`) so `ScaleToZeroCoordinator` forwards `lora_adapters: Vec<ResolvedLoraAdapter>` inside `WorkerBootstrapPayload`.
  - In `neargpu-node-agent` (both `main.rs` and `RealS3EngineSpawner` in `tunnel.rs`), pull each LoRA `.gguf` into `cache_dir` via `s3_sync::ensure_weights_from_s3` and pass `--lora-scaled <path1>:<scale1>,<path2>:<scale2>` to `llama-server`.
- **Alternatives considered**:
  - *Baking LoRA adapters into base `.gguf` files ahead of time*: Rejected — duplicates multi-GB base weights in S3/R2 for every repository adapter instead of streaming a small 10–100 MB adapter alongside cached base weights.

### 3. One-Shot `neargpu-node-agent run-job` & `adaptation_jobs` Ledger

- **Choice**:
  - Create `adaptation_jobs` table (`id`, `kind`: `"imatrix-quantize" | "finetune"`, `base_model_id`, `base_s3_uri`, `dataset_s3_uri`, `output_s3_uri`, `target_quant`, `params`: JSONB `{ chunks?, epochs?, learningRate? }`, `status`: `"pending" | "running" | "completed" | "failed" | "promoted" | "rejected"`, `baseline_score_pct`, `candidate_score_pct`, `error_message`, `created_at`, `updated_at`) and `GET /api/v1/jobs`, `POST /api/v1/jobs`, `PATCH /api/v1/jobs/:id`.
  - Add `neargpu-node-agent run-job <job_json_or_flag>` supporting:
    - `imatrix-quantize`: resolves base `.gguf` (via `s3_sync` or local path) and calibration text corpus (`s3://` or local file), invokes `LLAMA_IMATRIX_BIN` (default `/opt/homebrew/bin/llama-imatrix` or `llama-imatrix`) to produce `imatrix.gguf`, invokes `LLAMA_QUANTIZE_BIN` (`--allow-requantize --imatrix ...`) to produce `<target_quant>.gguf`, and uploads via `s3_sync::seed_file_to_s3` to `output_s3_uri`.
    - `finetune`: resolves base `.gguf` and training text corpus, invokes `LLAMA_FINETUNE_BIN` (`-m ... -f ... -o ... --epochs ... -lr ...`), and uploads via `s3_sync::seed_file_to_s3` to `output_s3_uri`.
  - Update `infra/containers/worker-cuda.Dockerfile` to copy `llama-imatrix`, `llama-quantize`, and `llama-finetune` alongside `llama-server` from the `llama.cpp` builder stage so cloud GPU pods can execute adaptation jobs identically to local Metal Macs.

### 4. `@neargpu/bench` Scorecard Gate & `ngpu adapt` Integration

- **Choice**:
  - Add `compareScorecards(baseline, candidate, { maxRegressionPct = 0 })` in `packages/bench/src/compare.ts` (exported from `@neargpu/bench` and wired to `--baseline <path> --max-regression-pct <n>` in `packages/bench/src/cli.ts`), computing `passRateDeltaPct`, `newlyResolved`, `regressedInstances`, `ttftDeltaMs`, and `completionTokensDelta`, returning `passed: candidate.passRatePct + 1e-9 >= baseline.passRatePct - maxRegressionPct`.
  - Add `ngpu adapters push|list|delete` and `ngpu adapt quantize|finetune|jobs|gate` in `packages/cli/src/cli.ts`.

## Risks / Trade-offs

- **[Risk] Re-quantizing an already-quantized `Q4_K_M` model during local offline testing reduces quality compared to `F16`/`BF16` inputs** → **Mitigation**: Pass `--allow-requantize` only when explicitly requested (or for offline E2E smoke tests where a 4B `Q4_K_M` fixture is already cached locally), document `BF16`/`F16` base weights for production `imatrix` runs in `docs/`, and rely on the `@neargpu/bench` promotion gate to block degraded outputs automatically.
- **[Risk] Incompatible LoRA tensor shapes crash `llama-server` on startup** → **Mitigation**: Validate `baseModelId` in `POST /api/v1/deployments` against the deployment's `modelId`, and fail fast in `wait_for_http_ready` (`try_wait`) so `ScaleToZeroCoordinator` surfaces a clear engine error rather than hanging until timeout.

## Migration Plan

1. Apply idempotent `CREATE TABLE IF NOT EXISTS` (`lora_adapters`, `adaptation_jobs`) and `ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "lora_adapters"` in `packages/db/src/migrate.ts`.
2. Deploy `neargpu-node-agent` and `neargpu-gateway` with `#[serde(default)]` protocol extensions so existing deployments without speculative decoding or LoRA adapters run unchanged.
3. Onboard speculative decoding, LoRA adapters, and `imatrix` jobs via `bun run ngpu` and gate candidate promotions with `bun run bench` / `bun run ngpu adapt gate`.
