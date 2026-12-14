# Proposal

## Why

With telemetry (`Measure`, Phase 1) and pooled multi-Mac + cloud-burst orchestration (`Operate & Scale`, Phase 2) in place, `nearGPU` still runs base GGUF weights with standard single-token autoregressive decoding and provides no built-in workflow to accelerate repetitive code edits, mount repository-specific LoRA adapters, or produce and benchmark-gate domain-calibrated `imatrix` quantizations and fine-tuned weights. Adding zero-draft N-gram and draft-model speculative decoding, S3-backed LoRA adapter mounting, and benchmark-gated adaptation jobs (`Adapt`, Phase 3) lets operators cut edit-turn latency and tailor open-weights models to their own repositories without risking silent accuracy regressions.

## What Changes

- **Speculative Decoding (`ModelEngineConfig` & `neargpu-node-agent`)**:
  - Extend `ModelEngineConfig` across TypeScript (`packages/db`, `apps/control-plane`, `packages/cli`) and Rust (`crates/protocol`, `crates/node-agent`) with structured `speculativeDecoding` options supporting zero-draft N-gram modes (`ngram-mod`, `ngram-simple`, `ngram-cache` via `--spec-type` and `--spec-ngram-mod-n-min` / `--spec-ngram-mod-n-max` / `--spec-ngram-mod-n-match`) as well as optional S3-synced draft models (`draft-simple`, `draft-eagle3` via `--spec-draft-model` and `--spec-draft-n-max`).
- **LoRA Adapter Catalog & Hot-Mounting (`lora_adapters`, `deployments`, `neargpu-node-agent`)**:
  - Add a `lora_adapters` PostgreSQL table (`id`, `name`, `base_model_id`, `s3_uri`, `default_scale`, `created_at`) and an idempotent `lora_adapters` JSONB binding column (`Array<{ id: string; scale?: number }>`) on `deployments`, exposed via `GET/POST/DELETE /api/v1/adapters` and resolved into `WorkerBootstrapPayload` by `GET /internal/deployments/:modelId`.
  - Extend `neargpu-node-agent` (across direct, `WORKER_USE_TUNNEL`, and `standby` modes) to pull and cache attached LoRA `.gguf` files from S3/R2 and pass `--lora-scaled <path>:<scale>,...` when starting `llama-server`.
- **Ephemeral `imatrix` Quantization & Fine-Tuning Jobs (`adaptation_jobs`, `neargpu-node-agent run-job`)**:
  - Add an `adaptation_jobs` table and `GET/POST/PATCH /api/v1/jobs` routes tracking `imatrix-quantize` (`llama-imatrix` + `llama-quantize --imatrix`) and `finetune` (`llama-finetune`) runs.
  - Implement `neargpu-node-agent run-job` to pull base weights and calibration/training corpora from S3 or local disk, execute `llama-imatrix` + `llama-quantize` or `llama-finetune`, and shard-upload the resulting `.gguf` artifact + `.manifest.json` back to S3/R2.
- **Benchmark Promotion Gate & `ngpu` CLI Workflows (`@neargpu/bench`, `@neargpu/cli`)**:
  - Add scorecard comparison and promotion gating (`compareScorecards`, `--baseline <scorecard.json>`, `--max-regression-pct <n>`) in `@neargpu/bench` verifying candidate `% Resolved` non-regression alongside TTFT and token throughput deltas.
  - Extend `ngpu` with `--spec-type` / `--spec-ngram-*` / `--spec-draft-s3-uri` flags on `models push`, `ngpu adapters push|list|delete`, `--adapters` on `deployments create`, and `ngpu adapt quantize|finetune|jobs|gate` commands.

## Capabilities

### New Capabilities
- `model-adaptation`: Ephemeral importance-matrix quantization (`llama-imatrix` + `llama-quantize`) and fine-tuning (`llama-finetune`) job execution with S3/R2 shard synchronization and benchmark-gated candidate promotion.

### Modified Capabilities
- `control-plane`: Add `lora_adapters` and `adaptation_jobs` persistence and `/api/v1/adapters` + `/api/v1/jobs` CRUD routes, idempotent `deployments.lora_adapters` migration, structured `speculativeDecoding` schema validation on `models`, and resolved LoRA adapter specs on `GET /internal/deployments/:modelId`.
- `worker-runtime`: Sync optional draft models and attached LoRA `.gguf` adapters from S3/R2, pass validated `--spec-type` / `--spec-ngram-mod-*` / `--spec-draft-*` and `--lora-scaled` flags to `llama-server`, and run one-shot `neargpu-node-agent run-job` adaptation workloads.
- `operator-cli`: Add `ngpu adapters push|list|delete`, speculative decoding options on `ngpu models push`, `--adapters` bindings on `ngpu deployments create`, and `ngpu adapt quantize|finetune|jobs|gate` workflows.
- `agentic-benchmarking`: Add baseline-vs-candidate scorecard comparison (`compareScorecards`, `--baseline`, `--max-regression-pct`) enforcing `% Resolved` non-regression and reporting latency/token deltas before promoting adapted models or speculative configs.

## Impact

- **Database & Control Plane (`packages/db`, `apps/control-plane`)**: Adds `lora_adapters` and `adaptation_jobs` tables, idempotent `ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "lora_adapters"` migration, and `/api/v1/adapters` + `/api/v1/jobs` routes; existing models and deployments remain 100% backwards-compatible.
- **Rust Protocol & Node Agent (`crates/protocol`, `crates/node-agent`)**: Extends `ModelEngineConfig` and `WorkerBootstrapPayload` with `#[serde(default)]` fields (`speculative_decoding`, `lora_adapters`) and adds `neargpu-node-agent run-job` using zero new external Cargo crates (`cargo test --workspace --offline`).
- **Bench & CLI (`packages/bench`, `packages/cli`, `docs/`, `scripts/e2e-offline.ts`)**: Adds comparison/gating in `@neargpu/bench`, adapter/adaptation commands in `ngpu`, updated operator docs, and offline end-to-end verification of `--spec-type ngram-mod`, `imatrix` quantization, and benchmark gating.
