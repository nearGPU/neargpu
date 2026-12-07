# nearGPU — Scale-to-Zero Multi-Provider GPU Inference

**nearGPU** is a private scale-to-zero GPU inference platform built with **Bun**, **Hono**, **Drizzle ORM**, **Better Auth**, and **Rust** — designed to serve **Open Weights** models across cloud and open-source GPU providers (**`aws/aws-emulator`**, **RunPod**, **Akash Network**, **OpenStack Nova/Ironic**, **Prime Intellect**, **AWS EC2**) to open-source coding harnesses (**OpenCode**, **Pi**, **`fx`**).

- **`$0` idle GPU cost:** Deployments rest at `0` replicas and wake on the first `/v1/chat/completions` or `/v1/messages` request, streaming SSE `: keepalive` frames during cold start and terminating automatically after `idleTimeoutSec`.
- **Zero-egress weight streaming:** Shards `.gguf` / `.safetensors` models into concurrent 16 MiB objects + manifest across **Cloudflare R2** (`$0` egress), **AWS S3**, or local **`aws/aws-emulator` S3**.
- **Sticky KV cache routing:** Prefix-hashes system prompts, tool schemas, and initial turns so multi-turn coding sessions stay pinned to warm `llama-server` KV slots.
- **100% offline testable:** Full scale-from-zero → live tool-calling inference → idle scale-to-zero lifecycle runs locally against **`aws/aws-emulator`** (`:9297`) + Apple Silicon Metal (`bun run e2e:offline`).

---

## Documentation

| Guide | What It Covers |
| :--- | :--- |
| [**Local Development & Offline Emulation**](./docs/local-development.md) | Prerequisites, starting `aws/aws-emulator`, seeding `.gguf` models, running the 3-process stack locally, and troubleshooting. |
| [**Cloud Deployment Guide**](./docs/cloud-deployment.md) | Deploying the Control Plane (Vercel Fluid Compute, Cloudflare Workers, or AWS containers), R2 zero-egress storage, Gateway, CUDA worker image, and multi-provider GPU registration. |
| [**Coding Harness Integration**](./docs/harnesses.md) | Step-by-step setup for **OpenCode**, **Pi**, **`fx`**, and `/v1/messages` clients, plus `idleTimeoutSec` and KV cache tuning. |
| [**Agentic & SWE-bench Evaluation**](./docs/benchmarks.md) | Evaluating models, quantizations, and harnesses offline (`local-polyglot`) or on **SWE-bench** (`predictions.jsonl`, `--docker-eval`, and token/TTFT scorecards). |
| [**API & Environment Reference**](./docs/api-reference.md) | Full HTTP reference for Control Plane (`/api/v1/*`, `/internal/*`) and Rust Gateway (`/v1/*`, `/internal/*`) plus all environment variables. |

---

## 5-Step Local Quickstart

```bash
# 1. Install dependencies & compile Rust workspace (vetted via bunfig.toml scanner + sfw)
sfw bun install
sfw cargo build --workspace

# 2. Start official aws/aws-emulator (local S3 + EC2 on https://127.0.0.1:9297)
bun run emulator:up

# 3. Download a tool-calling GGUF model once & seed into emulated S3
mkdir -p .data/models
curl -fL -C - -o .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
AWS_ENDPOINT_URL=https://127.0.0.1:9297 ./target/debug/neargpu-node-agent seed-s3 \
  .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf

# 4. Run the automated 8-stage offline scale-to-zero E2E suite (or follow docs/local-development.md for 3-terminal mode)
bun run e2e:offline

# 5. Point OpenCode, Pi, or fx at http://127.0.0.1:8080/v1 (preconfigured in opencode.json & configs/)
NGPU_API_KEY=ngpu_sk_local_dev_harness_key_0001 opencode
```

---

## Workspace Architecture

- **`packages/db`**: Drizzle PostgreSQL schema with automatic runtime switching between **PGlite** (offline filesystem / `memory://`) and **Neon Serverless** (`postgresql://...`).
- **`apps/control-plane`**: Portable **Hono** Web Fetch app + **Better Auth** + SHA-256 `ngpu_sk_...` harness keys + WebCrypto **AES-256-GCM** provider credential encryption, with entrypoints for **Bun** ([`src/server.ts`](./apps/control-plane/src/server.ts)), **Vercel Fluid Compute** ([`src/index.ts`](./apps/control-plane/src/index.ts)), and **Cloudflare Workers** ([`src/worker.ts`](./apps/control-plane/src/worker.ts)).
- **`crates/protocol`**: Shared Rust wire types for deployment topologies, runtime provider/S3 credentials, and worker bootstrap/registration payloads.
- **`crates/provisioner`**: `ComputeProvider` trait and drivers for `AwsEc2Provider` (`aws-sdk-ec2` + dual-compatible bash `cloud-init` `UserData`), `RunPodProvider`, `AkashProvider`, `OpenStackProvider`, and `PrimeIntellectProvider`.
- **`crates/node-agent`**: Native Rust worker sidecar handling concurrent S3/R2 shard synchronization, local manifest verification, **`llama-server`** / **`mistral.rs`** lifecycle, and `x-cluster-token` outbound registration/heartbeats.
- **`crates/local-reconciler`**: Offline bridge watching `ec2:DescribeInstances` on `aws/aws-emulator` (`:9297`) to spawn and reap local Metal `neargpu-node-agent` processes.
- **`crates/gateway`**: High-concurrency Rust (`axum`) data plane implementing `AuthVerifier` caching, single-flight cold-start wake coordination, SSE `: keepalive` holding, sticky prefix-hash routing, and idle reaper termination.
- **`infra/containers`**: Multi-stage Dockerfiles for `control-plane`, `gateway`, and `worker-cuda`.

---

## Common Scripts (`package.json`)

| Command | Description |
| :--- | :--- |
| `bun run emulator:up` | Build and start `aws/aws-emulator` on `https://127.0.0.1:9297` |
| `bun run emulator:down` | Stop the `aws/aws-emulator` Docker Compose stack |
| `bun run control-plane:start` | Start the standalone Bun Control Plane on `:3001` (seeds local dev catalog & key) |
| `bun run control-plane:dev` | Start the Control Plane in watch mode |
| `bun run gateway:start` | Run the Rust scale-to-zero Gateway (`crates/gateway`) |
| `bun run reconciler:start` | Run the local EC2 → Metal reconciler (`crates/local-reconciler`) |
| `bun run e2e:offline` | Execute the full 8-stage offline scale-to-zero E2E test (`scripts/e2e-offline.ts`) |
| `bun run bench` | Run `@neargpu/bench` (`--suite local-polyglot` or `--suite swebench`) |
| `bun test` | Run TypeScript unit & hosting-adapter tests |
| `bun run typecheck` | Type-check all TypeScript workspaces (`tsc --noEmit`) |
| `cargo test --workspace --offline` | Run all Rust workspace unit & integration tests offline |
