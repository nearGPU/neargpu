# Local Development & Offline Emulation Guide

This guide walks through running the complete scale-to-zero private inference platform **100% offline** on macOS (Apple Silicon Metal) or Linux using **`aws/aws-emulator`**, **PGlite** (embedded PostgreSQL), and **`llama-server`**.

---

## Prerequisites

- **Bun** (`>= 1.3`) and **`sfw`** (for vetted dependency installation)
- **Rust toolchain** (`cargo` / `rustc` with `edition = "2024"`)
- **Docker** (for the `aws/aws-emulator` container on `:9297`)
- **`llama-server`** (`brew install llama.cpp` on macOS, or `LLAMA_SERVER_BIN` pointing to your binary)
- Optional coding harnesses for interactive testing: **OpenCode** (`brew install opencode`), **Pi**, or **`fx`**

---

## 1. Install & Build

```bash
# Install TypeScript dependencies (vetted via bunfig.toml scanner + sfw)
sfw bun install

# Compile all Rust workspace binaries (gateway, provisioner, node-agent, local-reconciler)
sfw cargo build --workspace
```

---

## 2. Start `aws/aws-emulator` (Local S3 + EC2 on `:9297`)

Start the official AWS API emulator container (configured with `EMULATOR_TELEMETRY=off`):

```bash
bun run emulator:up
```

On first boot, `aws/aws-emulator` writes ephemeral local TLS and SigV4 credentials into `.data/aws-emulator/9297/`:

- `.data/aws-emulator/9297/ca.pem` — automatically trusted by `crates/provisioner`
- `.data/aws-emulator/9297/emulator_credentials` — automatically loaded when `AWS_ENDPOINT_URL` targets `127.0.0.1` or `localhost`

Check emulator health if needed:

```bash
curl --cacert .data/aws-emulator/9297/ca.pem https://127.0.0.1:9297/__admin/health
```

---

## 3. Download Once & Seed Open-Weights Model into Emulated S3

Download a tool-calling `.gguf` model once into `.data/models/`:

```bash
mkdir -p .data/models

# Fast 4B model (~2.4 GB) — great for rapid cold-start & CI testing
curl -fL -C - \
  -o .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
```

_(On a 64 GB Apple Silicon Mac, `unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF` `Q4_K_M` (~18.5 GB MoE) is an ideal daily-driver coding model.)_

Seed the model into `aws/aws-emulator` S3 (`s3://inference-weights/...`):

```bash
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
  ./target/debug/neargpu-node-agent seed-s3 \
  .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
```

> **Note on `aws/aws-emulator`'s 1 GiB S3 Cap:** `aws/aws-emulator` holds S3 objects in RAM and returns `503 ServiceUnavailable` past ~992 MiB. When targeting localhost, `seed-s3` automatically uploads the first 16 shards (256 MiB) + `.manifest.json` into `aws/aws-emulator` S3 and spills remaining shards to `.data/s3-overflow/` so multi-GB models (4B–30B+) stream cleanly offline. Against Cloudflare R2 or AWS S3, 100% of shards upload directly to S3.

---

## 4. Run the Interactive Stack Locally (3 Terminals)

### Terminal 1 — Control Plane (`:3001`, PGlite on disk)

```bash
bun run control-plane:start
```

By default in local mode (`SEED_LOCAL_DEFAULTS` enabled), the Control Plane:

- Persists PostgreSQL state in `.data/pglite`
- Registers the `local-aws-emulator` provider (`https://127.0.0.1:9297`), `qwen-coder` model, and `dep-qwen-coder-local` deployment (`minReplicas: 0`, `idleTimeoutSec: 600`)
- Seeds a ready-to-use local development harness key: **`ngpu_sk_local_dev_harness_key_0001`** (override via `BOOTSTRAP_DEV_API_KEY`)

### Terminal 2 — Rust Scale-to-Zero Gateway (`:8080` public, `:8081` internal)

```bash
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
S3_ENDPOINT_URL=https://127.0.0.1:9297 \
GATEWAY_CLUSTER_TOKEN=local-dev-cluster-token \
GATEWAY_PUBLIC_CONTROL_URL=http://127.0.0.1:8080 \
  ./target/debug/neargpu-gateway
```

### Terminal 3 — Local EC2 Reconciler (Bridges Emulated EC2 → Local Metal GPU)

```bash
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
GATEWAY_CLUSTER_TOKEN=local-dev-cluster-token \
  ./target/debug/neargpu-local-reconciler
```

---

## 5. Send Your First Scale-from-Zero Request

Initially, **zero `llama-server` processes are running** (`0 MB` GPU memory used):

```bash
curl -H "x-cluster-token: local-dev-cluster-token" http://127.0.0.1:8080/internal/fleet
# -> {"workers":[]}
```

Now send a streaming chat completion (or start `NGPU_API_KEY=ngpu_sk_local_dev_harness_key_0001 opencode`):

```bash
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ngpu_sk_local_dev_harness_key_0001" \
  -d '{
    "model": "qwen-coder",
    "stream": true,
    "messages": [{"role": "user", "content": "Write a hello world in Rust."}]
  }'
```

What happens automatically:

1. Gateway holds your SSE stream open, emitting `: keepalive` comment frames.
2. `AwsEc2Provider` calls `ec2:RunInstances` on `aws/aws-emulator` (`:9297`) with a `#!/usr/bin/env bash` `cloud-init` payload.
3. `neargpu-local-reconciler` detects the new EC2 instance, decodes `UserData`, and launches `neargpu-node-agent`.
4. `neargpu-node-agent` verifies/streams weights from `aws/aws-emulator` S3 into `.data/worker-cache/`, boots `llama-server` on Metal, and registers outbound with the Gateway.
5. Tokens stream back immediately; subsequent turns hit the warm KV cache in <100 ms; after `idleTimeoutSec` of inactivity, the Gateway calls `ec2:TerminateInstances` and frees GPU memory back to zero.

---

## 6. Operator CLI (`bun run ngpu`) & Pooled Multi-Mac Standby Workers

You can manage providers, model uploads, fallback deployments, API keys, and secondary Apple Silicon Metal workers with the `ngpu` operator CLI (`@neargpu/cli`).

### Authenticate and manage keys or models

Log in against your local Control Plane (`~/.config/neargpu/config.json` is written with `0600` permissions) and inspect live fleet or token telemetry:

```bash
# Authenticate with email/password (or pass --device for browser device-code flow)
bun run ngpu login \
  --control-plane-url http://127.0.0.1:3001 \
  --gateway-url http://127.0.0.1:8080 \
  --cluster-token local-dev-cluster-token \
  --email operator@local.inference \
  --password "your-strong-local-password" \
  --sign-up

# Upload a local .gguf file to S3 and register it in the catalog in one command
bun run ngpu models push \
  --id qwen-coder-4b \
  --file .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  --s3-uri s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  --s3-endpoint-url https://127.0.0.1:9297 \
  --vram-mb 4096

# Issue, list, or revoke scoped ngpu_sk_... harness keys
bun run ngpu keys create --name macbook-opencode --models qwen-coder
bun run ngpu keys list
bun run ngpu fleet
bun run ngpu usage --model qwen-coder
```

### Pool a second Mac over outbound WebSocket (`/internal/tunnel`)

You can run models on a separate Apple Silicon Mac (for example, a Mac Studio or Mac mini on your LAN, over Tailscale, or behind home NAT) without opening any inbound ports on that machine:

1. Register a `"remote-node"` standby pool and bind a deployment with optional fallback/burst providers:

   ```bash
   bun run ngpu providers add \
     --id mac-standby \
     --name "Secondary Mac Metal Pool" \
     --kind remote-node

   bun run ngpu deployments create \
     --id dep-qwen-hybrid \
     --model qwen-coder-4b \
     --provider mac-standby \
     --fallback-providers local-aws-emulator \
     --max-replicas 2 \
     --max-concurrent 2 \
     --idle-timeout 300
   ```

2. On the second Mac (with `llama-server` and `neargpu-node-agent` installed), join the Gateway outbound over `ws://` or `wss://`:

   ```bash
   bun run ngpu node join \
     --gateway-url http://<gateway-lan-or-tunnel-host>:8080 \
     --cluster-token local-dev-cluster-token \
     --node-id mac-studio-m2 \
     --vram-mb 65536
   ```

<!-- prettier-ignore -->
> [!NOTE]
> While idle, `neargpu-node-agent standby` uses `0 MB` of Metal GPU memory and sends `20s` WebSocket `Ping` keepalives. When a coding request arrives, the Gateway wakes `llama-server` over the WebSocket, streams SSE tokens back, and sends `StopEngine` once `idleTimeoutSec` elapses. If the standby Mac is asleep, disconnected, or saturated past `maxConcurrentPerWorker`, the Gateway automatically fails over or scales out (`1 -> maxReplicas`) across `fallbackProviderIds`.

### Cluster multiple Thunderbolt-connected Macs into one unified gang (`gang://`)

When a model's memory footprint exceeds any single Mac's unified memory (for example, running a 70B–120B checkpoint across two `64 GB` Macs for `128 GB` combined capacity), cable the Macs directly over Thunderbolt and register a `gang://` provider. `nearGPU` supports both Thunderbolt 3/4 IP Bridge TCP collectives (`ring`, `169.254.x.x`) and macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`, `--rdma-device`) while keeping HTTP/SSE ingress routed solely through Rank `0`'s outbound WebSocket tunnel.

1. Assign static link-local Thunderbolt Bridge addresses on each Mac (for example, `169.254.10.1` on Mac 0 and `169.254.10.2` on Mac 1), then register a `gang://` provider and an `--engine mlx` (or `--engine mistral-rs`) deployment:

   ```bash
   bun run ngpu providers add \
     --id tb-mac-gang \
     --name "Thunderbolt 2-Mac Gang" \
     --kind remote-node \
     --endpoint-url "gang://mac-studio-0,mac-studio-1?transport=auto"

   bun run ngpu models push \
     --id qwen-72b-mlx \
     --engine mlx \
     --s3-uri s3://inference-weights/qwen-72b-mlx-4bit \
     --vram-mb 98304 \
     --skip-seed

   bun run ngpu deployments create \
     --id dep-qwen-72b-gang \
     --model qwen-72b-mlx \
     --provider tb-mac-gang \
     --fallback-providers local-aws-emulator \
     --idle-timeout 300
   ```

2. Join each Mac to the Gateway, passing `--peer-addr` for the Thunderbolt Bridge IP and optional `--rdma-device` on Thunderbolt 5 Macs with RDMA enabled:

   ```bash
   # On Mac 0 (Rank 0 head node; omit --rdma-device on Thunderbolt 3/4 Macs to auto-select TCP ring)
   bun run ngpu node join \
     --gateway-url http://<gateway-host>:8080 \
     --cluster-token local-dev-cluster-token \
     --node-id mac-studio-0 \
     --vram-mb 65536 \
     --peer-addr 169.254.10.1 \
     --rdma-device rdma_en2

   # On Mac 1 (Rank 1 headless collective follower)
   bun run ngpu node join \
     --gateway-url http://<gateway-host>:8080 \
     --cluster-token local-dev-cluster-token \
     --node-id mac-studio-1 \
     --vram-mb 65536 \
     --peer-addr 169.254.10.2 \
     --rdma-device rdma_en2
   ```

3. Run `bun run ngpu fleet` to confirm both Macs report their Thunderbolt `peer=` address and `rdma=` status. When idle timeout elapses—or if any gang member disconnects mid-session—the Gateway fences and unloads every rank atomically so surviving Macs never leak unified memory.

### Speculative decoding, LoRA mounting & `imatrix` adaptation (`ngpu adapt`)

Enable zero-draft N-gram speculative decoding (`ngram-mod`), attach S3-backed LoRA `.gguf` adapters, or run domain-calibrated importance-matrix quantization (`llama-imatrix` + `llama-quantize`) gated on `@neargpu/bench` scorecards:

```bash
# 1. Register a model with zero-draft N-gram speculative decoding
bun run ngpu models push \
  --id qwen-coder-ngram \
  --s3-uri s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  --skip-seed \
  --spec-type ngram-mod \
  --spec-ngram-min 16 \
  --spec-ngram-max 48 \
  --spec-ngram-match 12

# 2. Optional: upload a LoRA .gguf adapter and bind it to a deployment
bun run ngpu adapters push \
  --id repo-style-lora \
  --base-model qwen-coder-ngram \
  --file ./adapters/repo-style.gguf \
  --s3-uri s3://inference-weights/adapters/repo-style.gguf \
  --s3-endpoint-url https://127.0.0.1:9297

bun run ngpu deployments create \
  --id dep-qwen-ngram-lora \
  --model qwen-coder-ngram \
  --provider local-aws-emulator \
  --adapters repo-style-lora:0.8

# 3. Run a domain-calibrated imatrix quantization job & gate promotion on scorecards
bun run ngpu adapt quantize \
  --base-model qwen-coder \
  --dataset ./corpora/repo-calibration.txt \
  --output-s3-uri s3://inference-weights/adapted/qwen-coder-imatrix-q4km.gguf \
  --target-quant Q4_K_M \
  --chunks 16 \
  --s3-endpoint-url https://127.0.0.1:9297

bun run ngpu adapt gate \
  --job-id <job-id> \
  --baseline .data/bench/baseline/scorecard.json \
  --candidate .data/bench/candidate/scorecard.json \
  --max-regression-pct 0
```

> **Tip:** For production `imatrix` calibration, pass unquantized `BF16` or `F16` base `.gguf` weights rather than re-quantizing an already-quantized artifact (pass `--allow-requantize` only for offline smoke testing).

---

## 7. One-Command Automated Offline E2E Suite

To verify the complete offline lifecycle (including Better Auth sign-up, `ngpu` CLI operations, `x-cluster-token` enforcement, reverse-WebSocket standby Metal inference, automatic failover to `aws/aws-emulator` EC2, live `opencode run` + `local-polyglot` benchmark, and idle scale-down to 0) in a single self-cleaning command:

```bash
bun run e2e:offline
```

---

## Troubleshooting

- **`seed-s3` fails with connection refused on `:9297`:** Ensure Docker is running and `bun run emulator:up` shows `neargpu-aws-emulator` healthy.
- **`aws/aws-emulator` container restarted and TLS fails:** Restarting the container without `.data/aws-emulator` volume persistence regenerates `ca.pem` and `emulator_credentials`. Always start via `bun run emulator:up` so `.data/aws-emulator/9297/` stays mounted in the workspace.
- **Replacing the default model locally:** Seed your new `.gguf` to `s3://inference-weights/<file>.gguf` and either set `DEFAULT_MODEL_S3_URI` before starting `control-plane` (with a fresh `.data/pglite` or `DATABASE_URL=memory://`) or register a new model and deployment via `POST /api/v1/models` and `POST /api/v1/deployments` (see [`docs/api-reference.md`](./api-reference.md)).
