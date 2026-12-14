# Tasks

## 1. Control Plane LoRA Catalog, Speculative Schema & Adaptation Job Ledger

- [ ] 1.1 Add `speculativeDecoding` validation on `ModelEngineConfig`, create `lora_adapters` and `adaptation_jobs` tables plus idempotent `deployments.lora_adapters` DDL in `packages/db`, implement `GET/POST/DELETE /api/v1/adapters`, `GET/POST/PATCH /api/v1/jobs`, and resolved `loraAdapters` on `GET /internal/deployments/:modelId` in `apps/control-plane`, and document the new endpoints in `docs/api-reference.md`, verifying unit and migration tests pass via `bun test` and `bun run typecheck`

## 2. Worker Runtime Speculative Decoding, LoRA Mounting & `run-job` Executor

- [ ] 2.1 Add `SpeculativeDecodingConfig`, `ResolvedLoraAdapter`, and `AdaptationJobSpec` in `crates/protocol` and forward `lora_adapters` in `crates/gateway`, implement `llama-server` speculative flag translation (`--spec-type`, `--spec-ngram-mod-*`, `--spec-draft-*`), S3 draft/LoRA sync (`--lora-scaled`), and `neargpu-node-agent run-job` (`imatrix-quantize` and `finetune`) in `crates/node-agent`, and bundle `llama-imatrix` / `llama-quantize` / `llama-finetune` in `infra/containers/worker-cuda.Dockerfile`, verifying Rust unit tests pass via `cargo test --workspace --offline`

## 3. Benchmark Scorecard Regression Comparison & Promotion Gate

- [ ] 3.1 Implement `compareScorecards` and `--baseline <scorecard.json> --max-regression-pct <n>` promotion gating in `packages/bench` (`src/compare.ts`, `src/cli.ts`, `src/index.ts`) and document baseline-vs-candidate regression gating in `docs/benchmarks.md`, verifying comparison unit tests pass via `bun test` and `bun run typecheck`

## 4. `ngpu` CLI Speculative, LoRA Adapter & Adaptation Commands

- [ ] 4.1 Extend `@neargpu/cli` (`packages/cli`) with speculative decoding flags on `ngpu models push`, `ngpu adapters push|list|delete`, `--adapters` bindings on `ngpu deployments create`, and `ngpu adapt quantize|finetune|jobs|gate`, and document speculative decoding, LoRA mounting, and `imatrix`/fine-tuning workflows in `docs/local-development.md`, `docs/cloud-deployment.md`, and `README.md`, verifying CLI unit tests pass via `bun test` and `bun run typecheck`

## 5. Offline End-to-End Speculative Decoding & Adaptation Gate Verification

- [ ] 5.1 Extend `scripts/e2e-offline.ts` to verify live `--spec-type ngram-mod` streaming inference on Metal, an offline `ngpu adapt quantize` (`llama-imatrix` + `llama-quantize`) job uploading sharded weights to `aws/aws-emulator` S3, and `ngpu adapt gate` scorecard non-regression promotion, verifying `bun test`, `cargo test --workspace --offline`, and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `speculative-lora-and-adaptation` once all atomic task commits are reviewed and verified.
