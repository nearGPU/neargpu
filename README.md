# nearGPU — Scale-to-Zero Multi-Provider GPU Inference

**nearGPU** is a private scale-to-zero GPU inference platform built with **Bun**, **Hono**, **Drizzle ORM**, **Better Auth**, and **Rust** — serving **open-weights** models via **`llama-server`**, **`Splash`**, **`MLX`**, and **`mistral.rs`** across pooled Apple Silicon Macs (including Thunderbolt `gang://` clusters) and cloud GPU providers (**`aws/aws-emulator`**, **RunPod**, **Akash Network**, **OpenStack Nova/Ironic**, **Prime Intellect**, **AWS EC2**) to open-source coding harnesses (**OpenCode**, **Pi**, **`fx`**).

- **`$0` idle GPU cost & crash-safe leases:** Deployments rest at `0` replicas and wake on the first `/v1/chat/completions` or `/v1/messages` request, streaming SSE `: keepalive` frames during cold start, cancelling in-flight generation slots on client disconnect (`CancelHttpRequest`), ending broken streams with endpoint-native SSE error events, persisting cloud `worker_leases` in PostgreSQL, and terminating automatically after `idleTimeoutSec`.
- **Pooled remote Macs, Thunderbolt gangs & cloud spillover:** Secondary Macs join outbound over WebSocket (`/internal/tunnel` via `ngpu node join`, `0 MB` idle GPU, zero inbound ports) either individually or as unified-memory Thunderbolt 3/4 TCP `ring` and Thunderbolt 5 RDMA `jaccl` gangs (`gang://`), recovering automatically if an engine crashes (`engineExited`); when local capacity is offline or saturated past `maxConcurrentPerWorker`, the Gateway automatically fails over and scales out (`1 -> maxReplicas`) across `fallbackProviderIds`.
- **Zero-egress weight & directory checkpoint streaming:** Shards `.gguf` / `.safetensors` files and multi-file MLX or `.safetensors` checkpoint directories into concurrent 16 MiB objects + `.manifest.json` across **Cloudflare R2** (`$0` egress), **AWS S3**, or local **`aws/aws-emulator` S3** (with background download continuation across spawn timeouts and automatic `/internal/s3-overflow` streaming across LAN Macs).
- **Sticky KV cache routing, multi-engine backends & adaptation:** Prefix-hashes system prompts, tool schemas, and initial turns onto warm engine slots across `llama-server`, Apple Silicon `Splash` (persistent SSD prefix checkpoints), and sharded `MLX` (`mlx-lm>=0.32` distributed HTTP server & `MLX_DISTRIBUTED_BIN`), with N-gram and draft-model speculative decoding (`ngram-mod`, `draft-eagle3`, `draft-dflash2`), S3-synced LoRA mounting (`--lora-scaled`), explicit provider targeting (`model@provider`, `x-ngpu-provider`, key pinning), and benchmark-gated `imatrix` quantization (`ngpu adapt`).
- **100% offline testable:** Full 15-stage scale-from-zero → live tool-calling & speculative inference → standby WebSocket tunnel + cloud failover → `imatrix` adaptation, `local-polyglot` & multi-stream `session-replay` benchmarking → enriched engine/cache/`tok/s` telemetry → idle scale-to-zero lifecycle runs locally against **`aws/aws-emulator`** (`:9297`) + Apple Silicon Metal (`bun run e2e:offline`).

---

## Documentation

| Guide                                                                    | What It Covers                                                                                                                                                                                                                                              |
| :----------------------------------------------------------------------- | :---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [**Progressive Developer Guide**](./docs/developer-guide.md)             | Step-by-step adoption path across four expertise tiers: harness users, local single-Mac developers, multi-Mac/cloud fleet operators, and ML systems engineers.                                                                                              |
| [**Local Development & Offline Emulation**](./docs/local-development.md) | Emulated-EC2 and no-reconciler single-Mac setups, LAN exposure (SSH, portless, Tailscale Serve), multi-Mac standby pooling, Thunderbolt `gang://` `mlx-lm` sharding, opt-in `Splash`, speculative decoding, and troubleshooting.                            |
| [**Your First Rented GPU**](./docs/first-rented-gpu.md)                  | From a Mac to the first answer of a GPU at RunPod, step by step: accounts, keys, commands, what it costs, and how to see that the GPU is gone again.                                                                                                        |
| [**Cloud Deployment Guide**](./docs/cloud-deployment.md)                 | Hosting Control Plane (Vercel Fluid Compute, Cloudflare Workers, containers) and Gateway (Cloudflare Containers Durable Object, `cloudflared`, containers), R2 storage, and per-provider guides for RunPod, AWS EC2, Akash, OpenStack, and Prime Intellect. |
| [**Coding Harness Integration**](./docs/harnesses.md)                    | Step-by-step setup for **OpenCode**, **Pi**, **`fx`**, and `/v1/messages` clients, explicit provider targeting (`model@provider`, `x-ngpu-provider`, key pinning), and context/streaming tuning.                                                            |
| [**Agentic & SWE-bench Evaluation**](./docs/benchmarks.md)               | Evaluating models, engines, quantizations, and harnesses offline (`local-polyglot`), under multi-stream concurrency (`session-replay` `1,2,4` streams), or on **SWE-bench** (`--docker-eval`, cached-token/`tok/s` scorecards, `--baseline`).               |
| [**API & Environment Reference**](./docs/api-reference.md)               | Full HTTP reference for Control Plane (`/api/v1/*`, `/internal/*`), Rust Gateway (`/v1/*`, `/internal/*`), `ngpu` CLI subcommands, and all environment variables.                                                                                           |
| [**Releasing**](./docs/releasing.md)                                     | Publishing the Rust crates to crates.io, `@neargpu/cli` to npm, the worker image to GitHub's registry, and the prebuilt Apple Silicon archive to `neargpu/tap/ngpu`.                                                                                        |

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

# 4. Run the automated 15-stage offline scale-to-zero E2E suite (or follow docs/local-development.md for interactive mode)
bun run e2e:offline

# 5. Point OpenCode, Pi, or fx at http://127.0.0.1:8080/v1 (preconfigured in opencode.json & configs/)
NGPU_API_KEY=ngpu_sk_local_dev_harness_key_0001 opencode
```

---

## Workspace Architecture

- **`packages/db`**: Drizzle PostgreSQL schema with automatic runtime switching between **PGlite** (offline filesystem / `memory://`) and **Neon Serverless** (`postgresql://...`), including `worker_leases`, `lora_adapters`, `adaptation_jobs`, and enriched `usage_events` (`cached_tokens`, `prompt_tok_per_sec`, `generation_tok_per_sec`, `engine`, `provider_id`) persistence and idempotent migrations.
- **`packages/cli`**: Operator CLI (`@neargpu/cli`, `bun run ngpu` or `npm install -g @neargpu/cli` on Node 20+/Bun) for Better Auth email / `deviceAuthorization` login (`0600` config), model & directory sharding (`models push|update|delete`), LoRA adapters, speculative decoding & deployment management (`deployments create|delete`), `adapt quantize|finetune|jobs|gate`, provider-pinned API keys, `node join` (`--peer-addr`, `--rdma-device`), `fleet`, and `usage` (`--engine`, `--provider`).
- **`packages/bench`**: Offline polyglot (`local-polyglot`), multi-stream recorded-session throughput (`session-replay` across `1,2,4` concurrent streams), and **SWE-bench** (`swebench`) evaluation runner dynamically propagating catalog `contextLength` and joining accuracy outcomes with streamed cached-token, TTFT, and `tok/s` telemetry plus baseline-vs-candidate promotion gates (`compareScorecards`).
- **`apps/control-plane`**: Portable **Hono** Web Fetch app + **Better Auth** (closed public sign-up after first operator unless `ALLOW_SIGN_UP=1`) + SHA-256 `ngpu_sk_...` harness keys + WebCrypto **AES-256-GCM** provider credential encryption, with entrypoints for **Bun** ([`src/server.ts`](./apps/control-plane/src/server.ts)), **Vercel Fluid Compute** ([`src/index.ts`](./apps/control-plane/src/index.ts)), and **Cloudflare Workers** ([`src/worker.ts`](./apps/control-plane/src/worker.ts)).
- **`crates/protocol`**: Shared Rust wire types for deployment topologies, fallback provider chains, Thunderbolt `gang://` descriptors, speculative decoding modes, persisted leases, and multiplexed WebSocket tunnel frames (`engineExited`, `CancelHttpRequest`).
- **`crates/provisioner`**: `ComputeProvider` trait and drivers for `AwsEc2Provider` (`aws-sdk-ec2` + dual-compatible bash `cloud-init` `UserData`), `RunPodProvider` (REST v2), `AkashProvider` (SDL v2.0 + Console API), `OpenStackProvider` (Nova/Ironic v2.1), and `PrimeIntellectProvider`.
- **`crates/node-agent`**: Native Rust worker sidecar handling concurrent S3/R2 file and tar-directory shard synchronization (with background download continuation and `/internal/s3-overflow` fallback), local manifest verification, **`llama-server`** / **`Splash`** / **`MLX`** (`mlx-lm` distributed HTTP server via `mlx_lm_launcher.py` & `MLX_DISTRIBUTED_BIN` with Rank `0` OOM guard) / **`mistral.rs`** lifecycle, crash reporting (`engineExited`), graceful `SIGTERM` cache flushes, and `neargpu-node-agent standby` / `WORKER_USE_TUNNEL` outbound WebSocket transport.
- **`crates/local-reconciler`**: Offline bridge watching `ec2:DescribeInstances` on `aws/aws-emulator` (`:9297`) to spawn and gracefully reap local Metal `neargpu-node-agent` processes.
- **`crates/gateway`**: High-concurrency Rust (`axum`) data plane implementing `AuthVerifier` caching, `/internal/tunnel` WebSocket termination & `CancelHttpRequest` propagation, atomic `gang://` RDMA/ring coordination & instant failure/crash recovery, `1 -> maxReplicas` concurrency autoscaling, explicit provider routing (`model@provider`, `x-ngpu-provider`, key pinning), ordered provider failover, sticky prefix-hash routing, per-chunk stream idle timeouts, endpoint-native SSE error events on broken streams, and idle reaper termination.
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
| `bun run gateway:start`            | Run the Rust scale-to-zero Gateway (`crates/gateway`). It needs `GATEWAY_CLUSTER_TOKEN`                                          |
| `bun run reconciler:start`         | Run the local EC2 → Metal reconciler (`crates/local-reconciler`)                                                                 |
| `bun run e2e:offline`              | Execute the automated offline scale-to-zero & standby-tunnel failover E2E suite (`scripts/e2e-offline.ts`)                       |
| `bun run bench`                    | Run `@neargpu/bench` (`--suite local-polyglot`, `--suite swebench`, or `--suite session-replay`)                                 |
| `bun run test`                     | Run TypeScript unit, CLI, and hosting-adapter tests across every workspace, each with a limit of one minute                      |
| `bun run typecheck`                | Type-check all TypeScript workspaces, `infra/cloudflare-gateway`, and `scripts/` (`bun check --no-script`)                       |
| `bun run lint`                     | Lint the TypeScript with oxlint, failing on warnings                                                                             |
| `bun run format`                   | Format TypeScript, Markdown, JSON, YAML, and TOML with `bun fmt` (`format:check` only checks)                                    |
| `bun run check:rust`               | Run `cargo fmt --check`, `cargo clippy` with warnings as errors, `cargo test`, and `cargo deny check`                            |
| `bun run check`                    | Run every local check: type check, format check, lint, `bun run test`, then `check:rust`                                         |
| `cargo test --workspace --offline` | Run all Rust workspace unit & integration tests offline                                                                          |
