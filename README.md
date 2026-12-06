# nearGPU — Scale-to-Zero Multi-Provider GPU Inference

A ****, private scale-to-zero GPU inference stack built with **Bun**, **Hono**, **Drizzle ORM**, **Better Auth**, and **Rust** — designed to run **Open Weights** models across multi-cloud and open-source GPU providers (**`aws/aws-emulator`**, **Akash Network**, **OpenStack Nova/Ironic**, **Prime Intellect**, **RunPod**, **AWS EC2**) and serve open-source coding harnesses (**OpenCode**, **Pi**, **`fx`**).

## Architecture

- **`packages/db`**: Drizzle PostgreSQL schema with a multi-hosting database adapter (**PGlite** offline on disk/memory ↔ **Neon Serverless** in cloud).
- **`apps/control-plane`**: Portable **Hono** Web Fetch API + **Better Auth** (`bearer`, `organization`, `deviceAuthorization`) + SHA-256 scoped `ngpu_sk_...` harness API keys + WebCrypto **AES-256-GCM** encrypted provider credentials, with native entrypoints for **Bun**, **Vercel Fluid Compute** ([`src/index.ts`](./apps/control-plane/src/index.ts)), and **Cloudflare Workers** ([`src/worker.ts`](./apps/control-plane/src/worker.ts)).
- **`crates/provisioner`**: Rust `ComputeProvider` trait with dedicated drivers and per-provider runtime credential injection for:
  - `AwsEc2Provider` (`aws-sdk-ec2` — dual-compatible `#!/usr/bin/env bash` `cloud-init` `UserData` running offline against **`aws/aws-emulator`** on `:9297` and on real AWS EC2 GPU AMIs)
  - `AkashProvider` (100% open-source Go provider grid via Akash SDL v2.0 + Console API)
  - `OpenStackProvider` (100% open-source Nova/Ironic sovereign/bare-metal GPU clouds)
  - `PrimeIntellectProvider` (multi-cloud GPU Pod REST API)
  - `RunPodProvider` (RunPod REST v1 GPU Pods API)
- **`crates/node-agent`**: Static Rust worker sidecar that streams sharded `.gguf`/`.safetensors` weights from S3-compatible storage (**`aws/aws-emulator` S3**, **Cloudflare R2**, or **AWS S3**) with manifest caching and launches **`llama-server`** (C++ Metal/CUDA) or **`mistral.rs`** (pure Rust).
- **`crates/local-reconciler`**: Watches `ec2:DescribeInstances` on `aws/aws-emulator` (`:9297`), decodes `cloud-init` `UserData`, and spawns/terminates local Apple Silicon Metal `node-agent` processes.
- **`crates/gateway`**: High-performance Rust (`axum`) data plane exposing `/v1/chat/completions`, `/v1/messages`, and `/v1/models` alongside `x-cluster-token`-authenticated `/internal/*` remote worker registration, single-flight cold-start SSE `: keepalive` holding, prefix-hash sticky KV routing, and automatic idle scale-to-zero.

## Supply-Chain Security

- Configured with Bun's native security scanner API in [`bunfig.toml`](./bunfig.toml).
- Run package installations and builds with real-time dependency vetting:
  ```bash
  sfw bun install
  sfw cargo build --workspace
  ```

## Cloud Deployment Workflows

### 1. Control Plane Hosting (Vercel, Cloudflare Workers, or AWS Containers)
- **Vercel Fluid Compute + Neon**: Deploy `apps/control-plane` using [`apps/control-plane/vercel.ts`](./apps/control-plane/vercel.ts) with `DATABASE_URL` (Neon), `BETTER_AUTH_SECRET`, `INTERNAL_CONTROL_SECRET`, and `PROVIDER_CREDENTIALS_KEY`.
- **Cloudflare Workers + Neon**: Deploy using [`apps/control-plane/wrangler.jsonc`](./apps/control-plane/wrangler.jsonc) (`wrangler deploy --cwd apps/control-plane`); secrets are isolated per request on the Worker `env` binding.
- **AWS ECS / App Runner**: Build [`infra/containers/control-plane.Dockerfile`](./infra/containers/control-plane.Dockerfile):
  ```bash
  docker build -f infra/containers/control-plane.Dockerfile -t neargpu-control-plane:latest .
  ```

### 2. Rust Gateway & Zero-Egress Weight Storage (Cloudflare R2 / AWS S3)
- Build [`infra/containers/gateway.Dockerfile`](./infra/containers/gateway.Dockerfile) and set `CONTROL_PLANE_URL`, `INTERNAL_CONTROL_SECRET`, `GATEWAY_PUBLIC_CONTROL_URL` (public HTTPS URL reachable by GPU workers), `GATEWAY_CLUSTER_TOKEN`, and `WORKER_CONTAINER_IMAGE`:
  ```bash
  docker build -f infra/containers/gateway.Dockerfile -t neargpu-gateway:latest .
  ```
- Store sharded model weights in **Cloudflare R2** (`s3EndpointUrl: "https://<account>.r2.cloudflarestorage.com"`, `s3Region: "auto"`) via `POST /api/v1/providers` to avoid cross-cloud egress charges when waking GPUs across RunPod, Akash, OpenStack, or Prime Intellect.

### 3. CUDA GPU Worker Image
- Build and push [`infra/containers/worker-cuda.Dockerfile`](./infra/containers/worker-cuda.Dockerfile) (`neargpu-node-agent` + CUDA `llama-server`, zero inbound ports):
  ```bash
  docker build -f infra/containers/worker-cuda.Dockerfile -t ghcr.io/your-org/neargpu-worker-cuda:latest .
  ```

## Offline End-to-End Verification (`aws/aws-emulator` + Apple Silicon Metal)

1. Start the official **`aws/aws-emulator`** (`aarch64`) container on `https://127.0.0.1:9297`:
   ```bash
   docker compose -f infra/aws-emulator/docker-compose.yml up -d --build
   ```
2. Run the full offline E2E lifecycle test (seeds `Qwen3-4B` into emulated S3, boots Control Plane + Gateway + Reconciler at `scale=0`, wakes GPU via `ec2:RunInstances` with bash `cloud-init` `UserData` and `x-cluster-token` verification, verifies OpenAI tool calling & **OpenCode CLI**, and verifies idle scale-to-zero termination):
   ```bash
   bun run scripts/e2e-offline.ts
   ```

## Harness Configurations

- **OpenCode**: [`opencode.json`](./opencode.json) (preconfigured in repo root)
- **Pi (`~/.pi/agent/models.json`)**: [`configs/pi-models.json`](./configs/pi-models.json)
- **`fx` (`~/.fx/settings.json`)**: [`configs/fx-settings.json`](./configs/fx-settings.json)
