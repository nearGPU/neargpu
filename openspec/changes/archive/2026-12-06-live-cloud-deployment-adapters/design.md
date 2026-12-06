# Design

## Context

See `proposal.md` for motivation. Today `apps/control-plane` boots as a standalone `Bun.serve` process reading `process.env` once at startup, `crates/provisioner` expects global process environment variables for cloud provider keys and aliases `Runpod` to `PrimeIntellectProvider`, `AwsEc2Provider` writes raw JSON into EC2 `UserData` (which Linux `cloud-init` ignores on real AMIs), and `crates/gateway` exposes worker registration only on an unauthenticated `127.0.0.1:8081` socket.

## Goals / Non-Goals

**Goals:**
- Provide zero-fork Control Plane entrypoints for standalone **Bun**, **Vercel Fluid Compute**, **Cloudflare Workers**, and **AWS** containers.
- Store per-provider API keys and S3/R2 credentials encrypted at rest in PostgreSQL (`AES-256-GCM`) and pass decrypted runtime credentials over the internal control-plane-to-gateway boundary.
- Enable remote cloud GPU workers (AWS EC2, Akash, OpenStack, Prime Intellect, RunPod) to boot a slim CUDA container (`neargpu-node-agent` + `llama-server`), pull weights from Cloudflare R2 or AWS S3, and register outbound over HTTPS to `neargpu-gateway`.
- Preserve 100% compatibility with the existing offline `aws/aws-emulator` + Apple Silicon Metal end-to-end test suite.

**Non-Goals:**
- Multi-region active-active gateway state synchronization (Durable Objects / Redis coordinator remains a separate future change).
- Automated DNS or TLS certificate provisioning on user cloud accounts.

## Decisions

1. **Request-Scoped Factory for Cloudflare Workers vs. Module Singleton for Vercel/Bun**
   - *Choice:* Keep `createControlPlaneApp(deps)` pure and introduce `apps/control-plane/src/worker.ts` (`fetch(request, env)`) which instantiates Neon + Better Auth from Cloudflare Worker `env` bindings per isolate/request, alongside `apps/control-plane/src/index.ts` exporting a Hono app for Vercel Fluid Compute (`vercel.ts`).
   - *Alternatives considered:* Mutating `globalThis.process.env` inside Workers middleware — rejected due to concurrent request race conditions across Worker bindings.

2. **WebCrypto AES-256-GCM Envelope Encryption for `encrypted_credentials`**
   - *Choice:* Use standard `crypto.subtle` (`AES-GCM` with 96-bit random IV prefixed to ciphertext, keyed by SHA-256 of `PROVIDER_CREDENTIALS_KEY` / `BETTER_AUTH_SECRET`) in `apps/control-plane/src/crypto.ts`.
   - *Rationale:* `crypto.subtle` is natively available identically in **Bun**, **Node.js 26 (Vercel)**, and **Cloudflare Workers** with zero native addon dependencies.

3. **Dual-Compatible Bash `cloud-init` `UserData` for `AwsEc2Provider`**
   - *Choice:* Emit a `#!/usr/bin/env bash` script in `AwsEc2Provider::spawn` containing a `# WORKER_BOOTSTRAP_B64=<base64>` marker line and a `docker run --gpus all -e WORKER_BOOTSTRAP_JSON=...` command. Update `neargpu-local-reconciler` to accept either raw JSON `UserData`, the `# WORKER_BOOTSTRAP_B64=` marker inside bash `UserData`, or the existing gateway `/internal/bootstrap/{join_token}` tag fallback.
   - *Rationale:* Real Ubuntu/Amazon Linux GPU AMIs execute `UserData` via `cloud-init` automatically, while offline `aws/aws-emulator` tests continue working with zero Docker-in-Docker overhead.

4. **Shared `GATEWAY_CLUSTER_TOKEN` + One-Time `join_token` on Gateway Ingress**
   - *Choice:* Mount `/internal/bootstrap/{join_token}`, `/internal/nodes/register`, and `/internal/nodes/heartbeat` on both the internal listener and (when enabled/configured) the public HTTPS router, requiring `x-cluster-token: <GATEWAY_CLUSTER_TOKEN>` when `GATEWAY_CLUSTER_TOKEN` is set, plus the existing single-use `join_token`. Embed `cluster_token` in `WorkerBootstrapPayload`.
   - *Alternatives considered:* Mutual TLS (mTLS) client certs per ephemeral GPU pod — rejected for v0 because decentralized/pod providers (Akash, RunPod) inject environment variables cleanly whereas distributing short-lived client PKI adds heavy operational setup; outbound TLS to the gateway's HTTPS endpoint + two-factor token (`cluster_token` + single-use `join_token`) secures transport and authenticity cleanly.

5. **Cloudflare R2 as Default Multi-Cloud Weight Store Pattern**
   - *Choice:* Allow `s3EndpointUrl`, `s3AccessKeyId`, and `s3SecretAccessKey` overrides in `WorkerBootstrapPayload` (resolved from model/deployment or provider config) so GPU workers on RunPod, Akash, OpenStack, or Prime Intellect can stream `.gguf`/`.safetensors` shards from **Cloudflare R2** (`https://<account>.r2.cloudflarestorage.com`) with `$0` egress fees.

## Risks / Trade-offs

- **[Plaintext bootstrap payload in cloud provider instance metadata]** → `WorkerBootstrapPayload` carries a single-use `join_token` (consumed immediately upon worker registration) and read-only S3/R2 object credentials scoped to the model weights bucket, bounding blast radius if provider metadata is inspected.
- **[Vercel Function 4.5 MB body cap]** → Documented and enforced by keeping `apps/control-plane` on Vercel/Workers (small JSON metadata payloads) while deploying `neargpu-gateway` via `infra/containers/gateway.Dockerfile` on container runtimes without response/request body caps.

## Migration Plan

1. Apply database/control-plane encryption and route additions backward-compatibly (`encrypted_credentials` is already nullable `text` in `compute_providers`).
2. Roll out protocol + provisioner + reconciler updates and verify `bun test` and `scripts/e2e-offline.ts` remain green offline.
3. Add container Dockerfiles and Vercel/Cloudflare hosting configs (`vercel.ts`, `wrangler.jsonc`) for cloud deployment.
