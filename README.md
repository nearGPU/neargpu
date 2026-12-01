# nearGPU — Scale-to-Zero Multi-Provider GPU Inference

A ****, private scale-to-zero GPU inference stack built with **Bun**, **Hono**, **Drizzle ORM**, **Better Auth**, and **Rust** — designed to run **Open Weights** models across multi-cloud and open-source GPU providers (**`aws/aws-emulator`**, **Akash Network**, **OpenStack Nova/Ironic**, **Prime Intellect**, **RunPod**, **AWS EC2**) and serve open-source coding harnesses (**OpenCode**, **Pi**, **`fx`**).

## Architecture

- **`packages/db`**: Drizzle PostgreSQL schema with a multi-hosting database adapter (**PGlite** offline on disk/memory ↔ **Neon Serverless** in cloud).
- **`apps/control-plane`**: Portable **Hono** Web Fetch API + **Better Auth** (`bearer`, `organization`, `deviceAuthorization`) + SHA-256 scoped `ngpu_sk_...` harness API keys + typed `vercel.ts` config.
- **`crates/provisioner`**: Rust `ComputeProvider` trait with drivers for:
  - `AwsEc2Provider` (`aws-sdk-ec2` — runs offline against **`aws/aws-emulator`** on `:9297` and against real AWS EC2)
  - `AkashProvider` (100% open-source Go provider grid via Akash SDL v2.0 + Console API)
  - `OpenStackProvider` (100% open-source Nova/Ironic sovereign/bare-metal GPU clouds)
  - `PrimeIntellectProvider` (multi-cloud GPU Pod REST API)
- **`crates/node-agent`**: Static Rust worker sidecar that streams `.gguf`/`.safetensors` weights from S3 (`aws/aws-emulator` S3, Cloudflare R2, or AWS S3) with ETag caching and launches **`llama-server`** (C++ Metal/CUDA) or **`mistral.rs`** (pure Rust).
- **`crates/local-reconciler`**: Watches `ec2:DescribeInstances` on `aws/aws-emulator` (`:9297`) and spawns/terminates local Apple Silicon Metal `node-agent` processes.
- **`crates/gateway`**: High-performance Rust (`axum`) data plane exposing `/v1/chat/completions`, `/v1/messages`, and `/v1/models` with single-flight cold-start SSE `: keepalive` holding, prefix-hash sticky KV routing, and automatic idle scale-to-zero.

## Supply-Chain Security

- Configured with Bun's native security scanner API in [`bunfig.toml`](./bunfig.toml).
- Run package installations and builds with real-time dependency vetting:
  ```bash
  sfw bun install
  sfw cargo build --workspace
  ```

## Offline End-to-End Verification (`aws/aws-emulator` + Apple Silicon Metal)

1. Start the official **`aws/aws-emulator`** (`aarch64`) container on `https://127.0.0.1:9297`:
   ```bash
   docker compose -f infra/aws-emulator/docker-compose.yml up -d --build
   ```
2. Run the full offline E2E lifecycle test (seeds `Qwen3-4B` into emulated S3, boots Control Plane + Gateway + Reconciler at `scale=0`, wakes GPU via `ec2:RunInstances`, verifies OpenAI tool calling & **OpenCode CLI**, and verifies idle scale-to-zero termination):
   ```bash
   bun run scripts/e2e-offline.ts
   ```

## Harness Configurations

- **OpenCode**: [`opencode.json`](./opencode.json) (preconfigured in repo root)
- **Pi (`~/.pi/agent/models.json`)**: [`configs/pi-models.json`](./configs/pi-models.json)
- **`fx.sh` (`~/.fx/settings.json`)**: [`configs/fx-settings.json`](./configs/fx-settings.json)
