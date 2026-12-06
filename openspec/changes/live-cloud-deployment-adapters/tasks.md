# Tasks

## 1. Control Plane Cloud Hosting & Encrypted Provider Credentials

- [x] 1.1 Implement WebCrypto AES-256-GCM credential encryption (`apps/control-plane/src/crypto.ts`), add `POST /api/v1/providers` and `POST /api/v1/deployments` with redacted public responses and decrypted runtime credentials on `GET /internal/deployments/:modelId`, and verify new encryption and route tests pass via `bun test`
- [x] 1.2 Add Vercel Fluid Compute (`apps/control-plane/src/index.ts`, `apps/control-plane/vercel.ts`) and Cloudflare Workers (`apps/control-plane/src/worker.ts`, `apps/control-plane/wrangler.jsonc`) hosting entrypoints with per-request `env` binding unit tests, and verify `bun test` and `bun run typecheck` pass

## 2. Protocol & Multi-Provider Cloud Orchestration

- [x] 2.1 Extend `crates/protocol` with runtime provider/S3 credentials and `cluster_token`, add dedicated `RunPodProvider` (`crates/provisioner/src/runpod.rs`), wire per-provider credentials across all drivers, emit dual-compatible bash `cloud-init` `UserData` in `AwsEc2Provider` and `crates/local-reconciler`, and verify unit tests pass via `cargo test --workspace --offline`

## 3. Authenticated Remote Worker Control Plane

- [x] 3.1 Expose `GATEWAY_PUBLIC_CONTROL_URL` and `x-cluster-token` authentication on `/internal/*` worker routes in `crates/gateway`, update `crates/node-agent` to send `x-cluster-token` and honor per-deployment S3/R2 credential overrides, and verify gateway/agent tests pass via `cargo test --workspace --offline`

## 4. Production Container Targets & End-to-End Verification

- [x] 4.1 Add multi-stage container builds (`infra/containers/control-plane.Dockerfile`, `infra/containers/gateway.Dockerfile`, `infra/containers/worker-cuda.Dockerfile`) and document Vercel, Cloudflare (Workers + R2), and AWS deployment workflows in `README.md`, verifying Dockerfile structure and `cargo build --workspace --offline`
- [x] 4.2 Run end-to-end system regression verification (`bun test`, `cargo test --workspace --offline`, and `bun run scripts/e2e-offline.ts`) confirming bash `cloud-init` `UserData` parsing, `x-cluster-token` worker registration, OpenCode CLI execution, and idle scale-to-zero pass
- [x] 4.3 Add comprehensive operator and developer documentation (`docs/local-development.md`, `docs/cloud-deployment.md`, `docs/api-reference.md`, `docs/harnesses.md`), root `README.md` quickstart, and `package.json` convenience scripts, verifying links, vendor-neutral constraints, and `bun run typecheck`

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `live-cloud-deployment-adapters` once all atomic task commits are reviewed and verified.
