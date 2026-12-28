# nearGPU — Scale-to-Zero Multi-Provider GPU Inference

**nearGPU** is a private scale-to-zero GPU inference platform built with **Bun**, **Hono**, **Drizzle ORM**, **Better Auth**, and **Rust** — designed to serve **Open Weights** models across pooled remote Apple Silicon Macs and cloud/open-source GPU providers (**`aws/aws-emulator`**, **RunPod**, **Akash Network**, **OpenStack Nova/Ironic**, **Prime Intellect**, **AWS EC2**) to open-source coding harnesses (**OpenCode**, **Pi**, **`fx`**).

- **`$0` idle GPU cost & crash-safe leases:** Deployments rest at `0` replicas and wake on the first `/v1/chat/completions` or `/v1/messages` request, streaming SSE `: keepalive` frames during cold start, persisting cloud `worker_leases` in PostgreSQL, and terminating automatically after `idleTimeoutSec`.
- **Pooled remote Macs & local-first cloud spillover:** Secondary Macs join outbound over WebSocket (`/internal/tunnel` via `bun run ngpu node join`, `0 MB` idle GPU, zero inbound ports); when local capacity is offline or saturated past `maxConcurrentPerWorker`, the Gateway automatically fails over and scales out (`1 -> maxReplicas`) across `fallbackProviderIds`.
- **Zero-egress weight streaming:** Shards `.gguf` / `.safetensors` models into concurrent 16 MiB objects + manifest across **Cloudflare R2** (`$0` egress), **AWS S3**, or local **`aws/aws-emulator` S3**.
- **Sticky KV cache routing & speculative/LoRA acceleration:** Prefix-hashes system prompts, tool schemas, and initial turns to pin multi-turn coding sessions to warm `llama-server` KV slots, with first-class N-gram/draft speculative decoding (`--spec-type`), S3-synced LoRA mounting (`--lora-scaled`), and benchmark-gated `imatrix` quantization (`ngpu adapt`).
- **100% offline testable:** Full scale-from-zero → live tool-calling & speculative inference → standby WebSocket tunnel + cloud failover → `imatrix` adaptation & benchmark gate → idle scale-to-zero lifecycle runs locally against **`aws/aws-emulator`** (`:9297`) + Apple Silicon Metal (`bun run e2e:offline`).

---

## Documentation

| Guide                                                                    | What It Covers                                                                                                                                                                                                    |
| :----------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [**Progressive Developer Guide**](./docs/developer-guide.md)             | Step-by-step adoption path across four expertise tiers: harness users, local single-Mac developers, multi-Mac/cloud fleet operators, and ML systems engineers.                                                    |
| [**Local Development & Offline Emulation**](./docs/local-development.md) | Prerequisites, starting `aws/aws-emulator`, seeding `.gguf` models, `bun run ngpu` CLI, multi-Mac standby pooling, and troubleshooting.                                                                           |
| [**Cloud Deployment Guide**](./docs/cloud-deployment.md)                 | Deploying Control Plane (Vercel Fluid Compute, Cloudflare Workers, AWS), Gateway (Cloudflare Containers Durable Object, `cloudflared`, or AWS), R2 zero-egress storage, and local-first → cloud-burst topologies. |
| [**Coding Harness Integration**](./docs/harnesses.md)                    | Step-by-step setup for **OpenCode**, **Pi**, **`fx`**, and `/v1/messages` clients, plus `idleTimeoutSec` and KV cache tuning.                                                                                     |
| [**Agentic & SWE-bench Evaluation**](./docs/benchmarks.md)               | Evaluating models, quantizations, and harnesses offline (`local-polyglot`) or on **SWE-bench** (`predictions.jsonl`, `--docker-eval`, token/TTFT scorecards, and `--baseline` regression gates).                  |
| [**API & Environment Reference**](./docs/api-reference.md)               | Full HTTP reference for Control Plane (`/api/v1/*`, `/internal/*`) and Rust Gateway (`/v1/*`, `/internal/*`) plus all environment variables.                                                                      |
| [**Releasing**](./docs/releasing.md)                                     | Publishing the Rust crates to crates.io and the `ngpu` CLI to npm: one-time setup, version bump, dry runs, and publish order.                                                                                     |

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

# 4. Run the automated 12-stage offline scale-to-zero E2E suite (or follow docs/local-development.md for 3-terminal mode)
bun run e2e:offline

# 5. Point OpenCode, Pi, or fx at http://127.0.0.1:8080/v1 (preconfigured in opencode.json & configs/)
NGPU_API_KEY=ngpu_sk_local_dev_harness_key_0001 opencode
```

---

## Workspace Architecture

- **`packages/db`**: Drizzle PostgreSQL schema with automatic runtime switching between **PGlite** (offline filesystem / `memory://`) and **Neon Serverless** (`postgresql://...`), including `worker_leases`, `lora_adapters`, and `adaptation_jobs` persistence and idempotent migrations.
- **`packages/cli`**: Operator CLI (`@neargpu/cli`, `bun run ngpu`) for Better Auth email / `deviceAuthorization` login (`0600` config), model & LoRA sharding/push, speculative decoding & deployment management, `adapt quantize|finetune|jobs|gate`, scoped API keys, `node join`, `fleet`, and `usage`.
- **`packages/bench`**: Offline polyglot (`local-polyglot`) and **SWE-bench** (`swebench`) evaluation runner joining accuracy outcomes with streamed token and TTFT telemetry plus baseline-vs-candidate promotion gates (`compareScorecards`).
- **`apps/control-plane`**: Portable **Hono** Web Fetch app + **Better Auth** + SHA-256 `ngpu_sk_...` harness keys + WebCrypto **AES-256-GCM** provider credential encryption, with entrypoints for **Bun** ([`src/server.ts`](./apps/control-plane/src/server.ts)), **Vercel Fluid Compute** ([`src/index.ts`](./apps/control-plane/src/index.ts)), and **Cloudflare Workers** ([`src/worker.ts`](./apps/control-plane/src/worker.ts)).
- **`crates/protocol`**: Shared Rust wire types for deployment topologies, fallback provider chains, persisted leases, and multiplexed WebSocket tunnel frames.
- **`crates/provisioner`**: `ComputeProvider` trait and drivers for `AwsEc2Provider` (`aws-sdk-ec2` + dual-compatible bash `cloud-init` `UserData`), `RunPodProvider`, `AkashProvider`, `OpenStackProvider`, and `PrimeIntellectProvider`.
- **`crates/node-agent`**: Native Rust worker sidecar handling concurrent S3/R2 shard synchronization, local manifest verification, **`llama-server`** / **`mistral.rs`** lifecycle, and `neargpu-node-agent standby` / `WORKER_USE_TUNNEL` outbound WebSocket worker transport.
- **`crates/local-reconciler`**: Offline bridge watching `ec2:DescribeInstances` on `aws/aws-emulator` (`:9297`) to spawn and reap local Metal `neargpu-node-agent` processes.
- **`crates/gateway`**: High-concurrency Rust (`axum`) data plane implementing `AuthVerifier` caching, `/internal/tunnel` WebSocket termination, `1 -> maxReplicas` concurrency autoscaling, ordered provider failover, sticky prefix-hash routing, and idle reaper termination.
- **`infra/containers` & `infra/cloudflare-gateway`**: Multi-stage Dockerfiles for `control-plane`, `gateway`, and `worker-cuda`, plus the optional Cloudflare Containers Durable-Object Gateway wrapper (`scheduling_policy = "durable_object"`).

---

## Common Scripts (`package.json`)

| Command                            | Description                                                                                                                      |
| :--------------------------------- | :------------------------------------------------------------------------------------------------------------------------------- |
| `bun run ngpu`                     | Run the operator CLI (`login`, `providers`, `models`, `adapters`, `deployments`, `adapt`, `keys`, `node join`, `fleet`, `usage`) |
| `bun run emulator:up`              | Build and start `aws/aws-emulator` on `https://127.0.0.1:9297`                                                                   |
| `bun run emulator:down`            | Stop the `aws/aws-emulator` Docker Compose stack                                                                                 |
| `bun run control-plane:start`      | Start the standalone Bun Control Plane on `:3001` (seeds local dev catalog & key)                                                |
| `bun run control-plane:dev`        | Start the Control Plane in watch mode                                                                                            |
| `bun run gateway:start`            | Run the Rust scale-to-zero Gateway (`crates/gateway`)                                                                            |
| `bun run reconciler:start`         | Run the local EC2 → Metal reconciler (`crates/local-reconciler`)                                                                 |
| `bun run e2e:offline`              | Execute the automated offline scale-to-zero & standby-tunnel failover E2E suite (`scripts/e2e-offline.ts`)                       |
| `bun run bench`                    | Run `@neargpu/bench` (`--suite local-polyglot` or `--suite swebench`)                                                            |
| `bun test`                         | Run TypeScript unit, CLI, and hosting-adapter tests across every workspace                                                       |
| `bun run typecheck`                | Type-check all TypeScript workspaces, `infra/cloudflare-gateway`, and `scripts/` (`bun check --no-script`)                       |
| `bun run lint`                     | Lint the TypeScript with oxlint, failing on warnings                                                                             |
| `bun run format`                   | Format TypeScript, Markdown, JSON, YAML, and TOML with `bun fmt` (`format:check` only checks)                                    |
| `bun run check:rust`               | Run `cargo fmt --check`, `cargo clippy` with warnings as errors, `cargo test`, and `cargo deny check`                            |
| `bun run check`                    | Run every local check: type check, format check, lint, `bun test`, then `check:rust`                                             |
| `cargo test --workspace --offline` | Run all Rust workspace unit & integration tests offline                                                                          |

`mise.toml` pins Bun 1.4.5 and `rust-toolchain.toml` pins Rust 1.100.1 with clippy and rustfmt (rustup installs it on the first `cargo` command in the repository). The formatting-only commits are listed in `.git-blame-ignore-revs`; `git config blame.ignoreRevsFile .git-blame-ignore-revs` hides them from `git blame`.
