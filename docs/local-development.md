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

Log in against your local Control Plane (`~/.config/neargpu/config.json` is written with `0600` permissions; set `NGPU_CONFIG_PATH` to use another file) and inspect live fleet or token telemetry. Sign up with any email except `operator@local.inference`: local seeding already creates that account, so `--sign-up` with it fails with `User already exists`.

```bash
# Authenticate with email/password (or pass --device for browser device-code flow)
bun run ngpu login \
  --control-plane-url http://127.0.0.1:3001 \
  --gateway-url http://127.0.0.1:8080 \
  --cluster-token local-dev-cluster-token \
  --email admin@local.inference \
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

   The Gateway listens on `127.0.0.1:8080` by default, so start it with `GATEWAY_PUBLIC_ADDR=0.0.0.0:8080` before another machine can join or send requests (see [Expose the Gateway to your LAN](#expose-the-gateway-to-your-lan) first). Set `--vram-mb` to the GPU memory that `llama-server --list-devices` reports on the joining Mac, minus some headroom: Metal exposes less than the installed memory (`53084 MiB` on a 64 GB M4 Max). Without the flag the node advertises `32768`.

   **If you pushed the model to the local emulator, copy the file to the second Mac.** The emulator holds only the first 256 MiB of a model. The rest stays in `.data/s3-overflow/` on the Mac that pushed it, so another Mac cannot download it. A worker that already has the full file skips the download, but it still reads the model's manifest from S3 on every start. It therefore needs the emulator's certificate and credentials, and port `9297` forwarded next to the Gateway's:

   ```bash
   # On the second Mac, in an empty folder: copy the worker, the credentials and the model
   ssh <user>@<gateway-mac> 'cd <repo> && tar cf - target/release/neargpu-node-agent \
     .data/aws-emulator/9297/ca.pem .data/aws-emulator/9297/emulator_credentials \
     .data/worker-cache/<bucket>/<model>.gguf' | tar xf -

   # Forward the Gateway and the emulator, and leave this running
   ssh -N -L 8080:127.0.0.1:8080 -L 9297:127.0.0.1:9297 <user>@<gateway-mac>

   # In a second terminal, in the same folder
   GATEWAY_CLUSTER_TOKEN=<token> ./target/release/neargpu-node-agent standby \
     --gateway-url http://127.0.0.1:8080 --node-id <name> --vram-mb <MiB>
   ```

   If the model's `extraArgs` name a draft model, copy that file to the same relative path too. With a real S3 or R2 bucket, the second Mac downloads the model itself, but not a draft model named that way.

   A provider without an endpoint URL wakes any idle standby Mac, and prefers the one whose node id equals the provider id. To choose the Mac per session, give each one its own provider and deployment, and ask for `<model>@<provider>` ([how to pick one](./harnesses.md#option-a-interactive-model-picker-modelidproviderid)).

<!-- prettier-ignore -->
> [!NOTE]
> While idle, `neargpu-node-agent standby` uses `0 MB` of Metal GPU memory and sends `20s` WebSocket `Ping` keepalives. When a coding request arrives, the Gateway wakes `llama-server` over the WebSocket, streams SSE tokens back, and sends `StopEngine` once `idleTimeoutSec` elapses. If the standby Mac is asleep, disconnected, or saturated past `maxConcurrentPerWorker`, the Gateway automatically fails over or scales out (`1 -> maxReplicas`) across `fallbackProviderIds`.

### Cluster multiple Thunderbolt-connected Macs into one unified gang (`gang://`)

When a model's memory footprint exceeds any single Mac's unified memory (for example, running a 70B–120B checkpoint across two `64 GB` Macs for `128 GB` combined capacity), cable the Macs directly over Thunderbolt and register a `gang://` provider. `nearGPU` supports both Thunderbolt 3/4 IP Bridge TCP collectives (`ring`, `169.254.x.x`) and macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`, `--rdma-device`) while keeping HTTP/SSE ingress routed solely through Rank `0`'s outbound WebSocket tunnel.

<!-- prettier-ignore -->
> [!IMPORTANT]
> **You supply the program that splits the model.** nearGPU reserves the Macs, connects them, and starts and stops them as one worker, but this repository has no program that loads part of a model on each Mac. Until `MLX_DISTRIBUTED_BIN` names one, a gang still answers requests, but Mac 0 loads the whole model in `llama-server` and the other Macs only hold a connection. The Gateway checks the gang's combined memory, so it accepts a model that Mac 0 cannot load. [Supply the MLX runner](#supply-the-mlx-runner) lists what the program has to do. If the model fits on one Mac, join each Mac as its own standby node instead, so that two requests can run on two GPUs.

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

#### Supply the MLX runner

Set `MLX_DISTRIBUTED_BIN` to the runner's path on every Mac, in the shell that runs `ngpu node join`. When a request wakes the gang, the worker on each Mac starts the runner with `--model <weights file> --alias <model id>`, then the model's `extraArgs`, then:

| Mac        | Last arguments                   |
| :--------- | :------------------------------- |
| Mac 0      | `--host 127.0.0.1 --port <port>` |
| Other Macs | `--headless-worker`              |

The worker also sets `MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_DISTRIBUTED_BACKEND` (`ring` or `jaccl`), `MLX_HOSTFILE` and `JACCL_COORDINATOR`. The runner on Mac 0 must answer `GET /health` within `120` seconds. It then receives every request for the gang.

`mlx_lm.server`, from the open-source `mlx-lm` package, serves `/health` and `/v1/chat/completions`, and splits the model types that `mlx-lm` can shard. It needs a wrapper to bridge these differences, and that combination has not been tested with nearGPU yet:

- **Arguments.** `mlx_lm.server` has no `--alias` or `--headless-worker` option.
- **Model name.** Requests carry the `--alias` value as their model. `mlx_lm.server` treats a name it does not know as a model to load, so map that name to the local folder.
- **Weights.** Workers download the one file that `--s3-uri` names, and an MLX model is a folder. Push the folder as a single archive and unpack it in the wrapper.
- **RDMA.** MLX reads `MLX_JACCL_COORDINATOR` and `MLX_IBV_DEVICES`. Copy the first from `JACCL_COORDINATOR`, and write the `devices` array from `MLX_HOSTFILE` to a file for the second. TCP `ring` needs neither.

RDMA also has to be turned on once on each Mac: start up in Recovery, run `rdma_ctl enable` in Terminal, and restart. `ibv_devices` then lists the names to pass as `--rdma-device`.

`--engine mistral-rs` cannot form a gang yet. `mistral.rs` requires `port` and `right_port` in its ring file, and nearGPU does not write them.

### Speculative decoding, LoRA mounting & `imatrix` adaptation (`ngpu adapt`)

Enable zero-draft N-gram speculative decoding (`ngram-mod`), attach S3-backed LoRA `.gguf` adapters, or run domain-calibrated importance-matrix quantization (`llama-imatrix` + `llama-quantize`) gated on `@neargpu/bench` scorecards.

<!-- prettier-ignore -->
> [!NOTE]
> **On a Mac, use shorter drafts for coding agents.** The `16`/`48`/`12` values in the example below suit a model that repeats prompt text word for word. Agents that number the lines they read, such as OpenCode, rarely give it 12 matching tokens in a row, and a Mac pays noticeably for each long draft it rejects. With Muse Glimmer 1.5 30B on an M4 Max, OpenCode-style edits ran at `0.94x` the normal speed with `16`/`48`/`12`, and at `1.34x` with `--spec-ngram-min 4 --spec-ngram-max 12 --spec-ngram-match 5`. Results vary by model, so measure yours. Alternate the two settings request by request, because a Mac slows down as it heats up.
>
> **If the model has its own draft model, use that instead.** Muse Glimmer 1.5 30B has a 1.9 GB DFlash-2 draft model. On the same Mac it ran OpenCode-style edits at `2.1x` the normal speed, and explanations and new code at `1.5x` to `1.7x`, where n-gram drafts barely help. With two requests at once, each ran at `2.0x` to `2.7x`. Adding n-gram drafts was slower than the draft model alone. The worker does not download a draft model for this mode, so put the file on the worker's disk and pass it in [`engineConfig.extraArgs`](./api-reference.md#get-apiv1models--post-apiv1models): `["--spec-type", "draft-dflash2", "-md", ".data/models/<draft>.gguf", "--spec-draft-n-max", "7", "--spec-draft-sampling", "probabilistic"]`. A relative path starts from the folder the worker runs in.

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

## 8. Single Mac as Gateway and Worker (Standby Tunnel, No Reconciler)

Sections 4 and 5 wake the model through emulated EC2 and `neargpu-local-reconciler`. To serve a model from one Mac to itself or to its LAN, a simpler layout is to run the Control Plane and Gateway natively and join the same machine as a `remote-node` standby worker. The reconciler is not involved.

| Process                      | Runs as                            | Listens on                                  |
| :--------------------------- | :--------------------------------- | :------------------------------------------ |
| `aws/aws-emulator`           | Docker container                   | `127.0.0.1:9297`                            |
| Control Plane                | Bun                                | `127.0.0.1:3001`                            |
| Gateway                      | Native binary                      | `127.0.0.1:8080` (public), `127.0.0.1:8081` |
| `neargpu-node-agent standby` | Native binary                      | Nothing; it dials out to the Gateway        |
| `llama-server`               | Child of the node agent while warm | An ephemeral localhost port                 |

Only the emulator needs Docker. It is still required in this layout because the worker loads weights only from S3-compatible storage (an `s3Uri` plus its manifest); it has no local-file path. To run without Docker, give the provider real S3 or R2 credentials instead.

### Build release binaries

```bash
sfw cargo build --release --bin neargpu-gateway --bin neargpu-node-agent
```

The `ngpu` CLI looks for `./target/debug/neargpu-node-agent`, then `./target/release/neargpu-node-agent`; set `NODE_AGENT_BIN` to choose one. A machine that only joins as a worker needs `llama-server` (`brew install llama.cpp`) and `sfw cargo build --release -p neargpu-node-agent`, nothing else.

### Start the stack

Generate the secrets once into a git-ignored file, so every process and every restart uses the same values:

```bash
mkdir -p .data/stack
(umask 077; cat > .data/stack/env <<EOF
export INTERNAL_CONTROL_SECRET=$(openssl rand -hex 32)
export GATEWAY_CLUSTER_TOKEN=$(openssl rand -hex 32)
export BETTER_AUTH_SECRET=$(openssl rand -hex 32)
export AWS_ENDPOINT_URL=https://127.0.0.1:9297
export S3_ENDPOINT_URL=https://127.0.0.1:9297
export GATEWAY_PUBLIC_CONTROL_URL=http://127.0.0.1:8080
EOF
)
```

Then start each process from the repository root, in its own terminal, after `. .data/stack/env`:

```bash
bun run emulator:up
bun run control-plane:start
./target/release/neargpu-gateway
GATEWAY_CONTROL_URL=http://127.0.0.1:8080 NODE_ID=this-mac NODE_VRAM_MB=48000 \
  ./target/release/neargpu-node-agent standby
```

Run the node agent from the repository root: it finds the emulator's CA and credentials under `.data/aws-emulator/9297/` by relative path. Pick `NODE_VRAM_MB` as described in section 6.

### Register and serve a model

```bash
bun run ngpu login \
  --control-plane-url http://127.0.0.1:3001 \
  --gateway-url http://127.0.0.1:8080 \
  --cluster-token "$GATEWAY_CLUSTER_TOKEN" \
  --email admin@local.inference \
  --password "your-strong-local-password" \
  --sign-up

bun run ngpu providers add --id local-mac --name "This Mac" --kind remote-node

bun run ngpu models push \
  --id my-model \
  --file .data/models/my-model-Q4_K_M.gguf \
  --s3-uri s3://inference-weights/my-model-Q4_K_M.gguf \
  --s3-endpoint-url https://127.0.0.1:9297 \
  --vram-mb 26000 \
  --context-length 32768

bun run ngpu deployments create \
  --id dep-my-model \
  --model my-model \
  --provider local-mac \
  --max-replicas 1 \
  --max-concurrent 2 \
  --idle-timeout 600
```

`bun run ngpu fleet` should list one standby node. The first `/v1/chat/completions` request for `my-model` then loads it; a 19.2 GB `Q4_K_M` file took about 10 seconds to first token on a 64 GB M4 Max.

Sizing and behavior to expect:

- **`--vram-mb`:** use the weights file size plus a few GB for the context cache, and keep it at or below what the node advertises. `26000` suits a 19.2 GB file.
- **Context:** `--context-length` sizes one pool that all request slots share (`llama.cpp` 1.2.0 opens four slots). One request can use the whole pool, and concurrent requests add up against it. Size it for your largest prompt plus whatever runs at the same time; a coding agent can send more than 25,000 tokens of instructions and tool definitions before the first user message.
- **Changing a model:** models have no update or delete route. To change the context length or engine arguments, push a second model id with `--skip-seed` and the same `--s3-uri`, then create a deployment for it. A standby node serves one model at a time, so a request for the other model returns `503` until the idle timeout releases the node or you restart the node agent.
- **Disk:** a pushed model is stored three times under `.data/`: your download in `models/`, the shards in `s3-overflow/`, and the reassembled file in `worker-cache/`. Delete the `models/` copy if you will not push it again.
- **Reasoning models:** models that think before answering can spend hundreds of tokens on a one-line reply. Use streaming and a client timeout of several minutes: the Gateway waits at most 300 seconds for a worker's response headers, and a non-streaming request only gets them once the whole reply is ready, so a slower one returns `502`. A request can lower the effort with `"reasoning_effort": "low"` when the model's chat template supports levels. To change the default for every request, register the model through `POST /api/v1/models` with `"extraArgs": ["--reasoning-effort", "low"]` in `engineConfig`; `ngpu models push` has no flag for it.

### Expose the Gateway to your LAN

Everything above listens on localhost. Before you bind the Gateway to the network, close the local-development defaults:

1. **Keep `GATEWAY_CLUSTER_TOKEN` set.** The `/internal/*` worker routes are served on the public listener as well.
2. **Turn seeding off and revoke the dev key.** With seeding on, the Control Plane creates `operator@local.inference` with the password written in `apps/control-plane/src/server.ts`, and on every start it inserts a new enabled `ngpu_sk_local_dev_harness_key_0001` row, so a revoked dev key works again after the next restart. Add `export SEED_LOCAL_DEFAULTS=0` to `.data/stack/env`, restart the Control Plane, and revoke the key from the seeded account:

   ```bash
   export NGPU_CONFIG_PATH=$(mktemp -d)/operator.json
   bun run ngpu login --control-plane-url http://127.0.0.1:3001 --gateway-url http://127.0.0.1:8080 \
     --email operator@local.inference --password '<password from server.ts>'
   bun run ngpu keys list
   bun run ngpu keys revoke <keyId>
   unset NGPU_CONFIG_PATH
   ```

3. **Issue one key per client,** scoped to the models it may use, so you can revoke one without cutting off the others:

   ```bash
   bun run ngpu keys create --name teammate-laptop --models my-model
   ```

4. **Restart the Gateway with `GATEWAY_PUBLIC_ADDR=0.0.0.0:8080`.** The Control Plane and the internal listener stay on localhost. The standby node reconnects by itself; a warm model is dropped and reloads on the next request.

Clients then use `http://<this-mac>:8080/v1` with their key (see [`docs/harnesses.md`](./harnesses.md)). This is plain HTTP, so the key and prompts cross the network unencrypted: use it on a trusted network only, or put the Gateway behind TLS as in [`docs/cloud-deployment.md`](./cloud-deployment.md). This layout was verified with the seeded local catalog present on first start.

### Or forward the Gateway over SSH

If the client can open an SSH session to this Mac, you do not need to bind the Gateway to the network. Leave it on `127.0.0.1` (skip step 4) and run this on the client:

```bash
ssh -N -L 8080:127.0.0.1:8080 <user>@<this-mac>
```

The client then uses `http://127.0.0.1:8080/v1`, and the key and prompts travel inside the SSH session. A health check and a streamed chat request were verified through such a forward.

- **Remote Login must be on** on this Mac (System Settings → General → Sharing → Remote Login). It gives every allowed user a shell here, which is far more than an API key grants, so restrict it to specific users and prefer this for your own machines.
- **Steps 1 to 3 still apply.** Anyone who can open the forward reaches the same listener a LAN client would.
- **The forward ends when the SSH session does.** Requests fail with connection refused until it is restarted.

---

## Troubleshooting

- **`seed-s3` fails with connection refused on `:9297`:** Ensure Docker is running and `bun run emulator:up` shows `neargpu-aws-emulator` healthy.
- **`aws/aws-emulator` container restarted and TLS fails:** Restarting the container without `.data/aws-emulator` volume persistence regenerates `ca.pem` and `emulator_credentials`. Always start via `bun run emulator:up` so `.data/aws-emulator/9297/` stays mounted in the workspace.
- **Replacing the default model locally:** Seed your new `.gguf` to `s3://inference-weights/<file>.gguf` and either set `DEFAULT_MODEL_S3_URI` before starting `control-plane` (with a fresh `.data/pglite` or `DATABASE_URL=memory://`) or register a new model and deployment via `POST /api/v1/models` and `POST /api/v1/deployments` (see [`docs/api-reference.md`](./api-reference.md)).
- **`ngpu login --sign-up` fails with `User already exists`:** the email is `operator@local.inference`, which local seeding creates. Sign up with another email.
- **`sfw cargo build` fails with `SSL certificate problem: unable to get local issuer certificate`:** cargo does not trust the firewall's certificate for `index.crates.io`. Run the build as `sfw sh -c 'CARGO_HTTP_CAINFO="$SSL_CERT_FILE" exec cargo build --workspace'`, which keeps the dependency checks on.
- **Another machine cannot reach the Gateway on `:8080`:** it listens on `127.0.0.1` unless `GATEWAY_PUBLIC_ADDR` says otherwise. Follow [Expose the Gateway to your LAN](#expose-the-gateway-to-your-lan).
