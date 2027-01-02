# nearGPU

Open-weights models for OpenCode, Pi and `fx`, on your local and remote GPUs.

Local means your own Macs, which answer first. Remote means a cloud GPU in your own account, which nearGPU rents only while your Macs are busy. After ten idle minutes, the model leaves the Mac's memory, and the rented GPU is gone. So while nobody asks, no GPU costs money.

Your own Macs work today, and so does renting from RunPod or AWS EC2: see [what works today](#what-works-today).

- **Your harness gets one address.** It speaks the OpenAI format (`/v1/chat/completions`) and the Anthropic one (`/v1/messages`). [OpenCode, Pi and `fx`](./docs/harnesses.md) need only a few lines of settings.
- **Your Macs answer first.** One is enough. Others join by connecting out, so they need no open port. Two Macs can hold one model that is too large for either.
- **A rented GPU steps in** when your Macs are busy, offline or too small for the model.
- **The request waits** while a model loads, for up to five minutes. On a 64 GB M4 Max, a 19 GB model gives its first word after about 10 seconds.

You run every part yourself, with the models you choose: GGUF files on `llama.cpp`, or MLX folders on `mlx-lm`. There is no nearGPU service in between.

If one Mac is all you need, [Ollama](https://github.com/ollama/ollama) and [llama-swap](https://github.com/mostlygeek/llama-swap) are quicker to set up, and they can unload idle models too. nearGPU is for when one Mac isn't enough.

## What works today

As of version 0.4.1, 2 January 2027:

- **One Mac** works, on Apple silicon.
- **Several Macs** work. Holding one model on two Macs is new and has had little use.
- **Renting from RunPod or AWS EC2** works. We have run Qwen3 4B on four GPU models at RunPod and on `g6.xlarge` at AWS EC2, and nearGPU deleted every machine by itself. Larger models haven't been tried there yet, so watch your first rented GPU on the provider's own page as well.
- **Renting from Akash, Prime Intellect or OpenStack** isn't ready. No machine starts at the first two. OpenStack needs an image of your own, and nearGPU can't delete a server there once the login token has expired.

If you have an earlier version, [update to 0.4.1](https://github.com/nearGPU/neargpu/releases/tag/v0.4.1). Before 0.4.1, `ngpu` could run code from the folder you were in, and a second Control Plane destroyed the database. 0.1.0 and 0.2.0 also had gaps around rented machines and open lists on the Control Plane.

## Try it on one Mac

There is no installer for the whole stack yet. The Homebrew package lacks the Control Plane, the part that keeps your keys and the list of models. So you build nearGPU from this repository, with Bun, Rust, Docker and `llama.cpp`.

1. The [local guide](./docs/local-development.md) begins with the full list of what you need. Follow its sections 1 to 3.
2. Go on with [section 8](./docs/local-development.md#8-single-mac-as-gateway-and-worker-standby-tunnel-no-reconciler), which starts every part and adds your model.
3. Ask your model something with the request from [section 5](./docs/local-development.md#5-send-your-first-scale-from-zero-request). Put your model's name in place of `qwen-coder`.
4. Connect [OpenCode, Pi or `fx`](./docs/harnesses.md).

To rent a GPU at RunPod from your Mac instead, follow [Your First Rented GPU](./docs/first-rented-gpu.md). That guide uses the Homebrew package and needs neither Rust nor Docker.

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

## Run the end-to-end test

The test takes a small model from zero to an answer and back on your Mac, and stops what it started. To keep nearGPU running, use [Try it on one Mac](#try-it-on-one-mac) instead.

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

# 4. Run the automated 15-stage offline scale-to-zero E2E suite
bun run e2e:offline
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
