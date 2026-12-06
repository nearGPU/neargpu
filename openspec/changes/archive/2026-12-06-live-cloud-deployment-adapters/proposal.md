# Proposal

## Why

While the private inference stack already runs end-to-end offline against `aws/aws-emulator` and Apple Silicon Metal, deploying the control plane, gateway, and ephemeral GPU workers across real cloud environments requires concrete hosting entrypoints (Vercel, Cloudflare Workers/Containers, AWS containers), encrypted per-provider credentials, cloud-init/CUDA worker images, and authenticated public worker registration over untrusted networks.

## What Changes

- Introduce **multi-cloud hosting entrypoints and container builds**:
  - **Vercel Fluid Compute** zero-config Hono entrypoint (`apps/control-plane/src/index.ts` + `vercel.ts`) backed by Neon serverless PostgreSQL.
  - **Cloudflare Workers** entrypoint (`apps/control-plane/src/worker.ts` + `wrangler.jsonc`) binding per-request `env` secrets (`DATABASE_URL`, `BETTER_AUTH_SECRET`, `INTERNAL_CONTROL_SECRET`) and Cloudflare R2 zero-egress S3 weight storage configuration.
  - **Multi-stage production `Dockerfile`s** for the Bun Control Plane, static Rust `neargpu-gateway`, and CUDA `neargpu-node-agent` + `llama-server` GPU worker image (`infra/containers/`).
- Add **envelope-encrypted provider credentials & live catalog mutation routes** (`POST /api/v1/providers`, `POST /api/v1/deployments`) in the Control Plane using WebCrypto AES-256-GCM, delivering decrypted provider API keys and custom S3/R2 storage endpoints to the gateway over `/internal/deployments/:modelId`.
- Upgrade **multi-provider GPU orchestration** with a dedicated **`RunPodProvider`** REST driver, per-provider credential injection (removing reliance on global gateway env vars), and a valid `#!/usr/bin/env bash` cloud-init `UserData` bootstrap script in **`AwsEc2Provider`** that launches the CUDA worker container on real EC2 while remaining compatible with `aws/aws-emulator` offline reconciliation.
- Enable **remote worker outbound registration** in `neargpu-gateway` via `GATEWAY_PUBLIC_CONTROL_URL` and shared cluster-token header verification alongside one-time `join_token` validation so GPU workers on Akash, OpenStack, Prime Intellect, RunPod, and AWS EC2 can register safely over HTTPS without requiring a separate private-only port.

## Capabilities

### New Capabilities
- `cloud-hosting`: Multi-hosting entrypoints, per-request Worker bindings, R2/S3 storage configuration, and slim container images for deploying the Control Plane, Gateway, and CUDA GPU workers to Vercel, Cloudflare, and AWS.

### Modified Capabilities
- `control-plane`: Add AES-256-GCM provider credential encryption, provider/deployment creation endpoints, and decrypted provider credential + S3/R2 endpoint resolution on `GET /internal/deployments/:modelId`.
- `provider-orchestration`: Add dedicated `RunPodProvider` implementation, per-provider runtime credential injection, and cloud-init `#!/usr/bin/env bash` `UserData` generation in `AwsEc2Provider` compatible with both real Linux EC2 AMIs and offline `aws/aws-emulator`.
- `neargpu-gateway`: Support advertising an external `GATEWAY_PUBLIC_CONTROL_URL` and mounting authenticated `/internal/*` node bootstrap/registration/heartbeat routes on public HTTPS ingress for cross-cloud GPU workers.

## Impact

- `crates/protocol`: Extend `ProviderRecord` / topology payloads with optional runtime credentials and S3 storage overrides.
- `packages/db` & `apps/control-plane`: Add WebCrypto AES-256-GCM credential cipher (`src/crypto.ts`), `POST /api/v1/providers`, `POST /api/v1/deployments`, Vercel `src/index.ts`, and Cloudflare Workers `src/worker.ts` + `wrangler.jsonc`.
- `crates/provisioner` & `crates/local-reconciler`: Add `src/runpod.rs`, wire provider credentials from `ProviderRecord`, emit bash cloud-init `UserData` in `aws_ec2.rs`, and parse embedded `WORKER_BOOTSTRAP_JSON` in `local-reconciler`.
- `crates/gateway`: Allow serving `/internal/*` worker control routes on the main ingress router protected by cluster token + `join_token`, configurable via `GATEWAY_PUBLIC_CONTROL_URL`.
- `infra/containers`: Add `control-plane.Dockerfile`, `gateway.Dockerfile`, and `worker-cuda.Dockerfile`.
