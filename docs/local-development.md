# Local Development & Offline Emulation Guide

This guide walks through running the complete scale-to-zero private inference platform **100% offline** on macOS (Apple Silicon Metal) or Linux using **`aws/aws-emulator`**, **PGlite** (embedded PostgreSQL), and **`llama-server`**.

---

## Prerequisites

- **Bun** (`>= 1.3`) and **`sfw`** (for vetted dependency installation)
- **Rust toolchain** (`cargo` / `rustc` with `edition = "2024"`)
- **Docker** (for the `aws/aws-emulator` container on `:9297`)
- **`llama-server`** (`brew install llama.cpp` on macOS, or `LLAMA_SERVER_BIN` pointing to your binary)
- Optional Apple Silicon engines: **`mlx-lm`** (`>= 0.32` on Python 3.11+, probed via `MLX_PYTHON_BIN` / `python3` to split `--engine mlx` folders across Thunderbolt `gang://` Macs) or **`splash`** (`SPLASH_BIN` for `--engine splash` single-Mac persistent SSD caching)
- Optional coding harnesses for interactive testing: **OpenCode** (`brew install opencode`), **Pi**, or **`fx`**
- _(Tip: On a secondary worker machine that does not need a repository checkout, you can install `brew install neargpu/tap/ngpu` on Apple Silicon macOS — or `npm install -g @neargpu/cli` and `cargo install neargpu-node-agent`; see [`releasing.md`](./releasing.md).)_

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

- `.data/aws-emulator/9297/ca.pem` — the certificate that vouches for the emulator
- `.data/aws-emulator/9297/emulator_credentials` — its keys

The Gateway and the workers find both files when you start them from the root of the repository. They use them only for an emulator on the same machine, at `127.0.0.1` or `localhost`. For one on another machine, set `AWS_CA_BUNDLE`, `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.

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

Seed the `.gguf` file (or an unpacked MLX / `.safetensors` checkpoint directory, which `seed-s3` packs automatically into concurrent 16 MiB tar shards + `.manifest.json`) into `aws/aws-emulator` S3 (`s3://inference-weights/...`):

```bash
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
  ./target/debug/neargpu-node-agent seed-s3 \
  .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
```

> **Note on `aws/aws-emulator`'s 1 GiB S3 Cap:** `aws/aws-emulator` holds S3 objects in RAM and returns `503 ServiceUnavailable` past ~992 MiB. When targeting localhost, `seed-s3` automatically uploads the first 16 shards (256 MiB) + `.manifest.json` into `aws/aws-emulator` S3 and spills remaining shards to `.data/s3-overflow/` so multi-GB models (4B–30B+) stream cleanly offline. Against Cloudflare R2 or AWS S3, 100% of shards upload directly to S3.

> **Seed again after the emulator restarts:** `aws/aws-emulator` loses its S3 objects when it stops, for example when you quit Docker or reboot. The catalog still lists your models, but waking one fails with `S3 GetObject failed` and `404 Not Found`, even if its weights are still in `.data/worker-cache/`. Run `seed-s3` again with the same file and the same `s3://` address, once for each file or folder the model uses (weights, draft model, LoRA adapters). It only uploads files, so the model's settings in the catalog stay as they are.

---

## 4. Run the Interactive Stack Locally (3 Terminals)

### Terminal 1 — Control Plane (`:3001`, PGlite on disk)

```bash
bun run control-plane:start
```

By default in local mode (`SEED_LOCAL_DEFAULTS` enabled), the Control Plane:

- Persists PostgreSQL state in `.data/pglite`, which only one Control Plane at a time can use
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

When you stop it with `Ctrl-C`, it waits until its workers have unloaded their models.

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

Log in against your local Control Plane (`~/.config/neargpu/config.json` is written with `0600` permissions; set `NGPU_CONFIG_PATH` to use another file) and inspect live fleet or token telemetry. Sign up with any email except `operator@local.inference`: local seeding already creates that account, so `--sign-up` with it fails with `User already exists`. Sign-up stays open while the Control Plane seeds its local defaults; with `SEED_LOCAL_DEFAULTS=0` the first account closes it.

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
bun run ngpu usage --model qwen-coder --engine llama-server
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

   Start a worker in a folder of your own, not in a repository that somebody else has written. It keeps its models in `.data/worker-cache` of the current folder, and takes a file that lies there already for a model if the size fits. To keep them elsewhere, set `WORKER_CACHE_DIR`.

   The Gateway listens on `127.0.0.1:8080` by default, so make it reachable before another machine can join or send requests (see [Expose the Gateway to your LAN](#expose-the-gateway-to-your-lan) first). Set `--vram-mb` to the GPU memory that `llama-server --list-devices` reports on the joining Mac, minus some headroom: Metal exposes less than the installed memory (`53084 MiB` on a 64 GB M4 Max). Without the flag the node advertises `32768`.

   **If you pushed the model to the local emulator, the second Mac streams overflow shards from the Gateway automatically.** The emulator holds only the first 256 MiB of a model in RAM and spills remaining shards into `.data/s3-overflow/` on the Gateway Mac. When a remote worker misses a local overflow shard, it fetches that shard automatically from `GET /internal/s3-overflow/{bucket}/{shard_file}` using `x-cluster-token`, so you do not need to copy multi-gigabyte `.gguf` files or MLX folders across machines. Copy only the worker binary and the emulator's certificate and credentials, and forward port `9297` alongside `8080`:

   ```bash
   # On the second Mac, in an empty folder: copy the worker binary and emulator credentials
   ssh <user>@<gateway-mac> 'cd <repo> && tar cf - target/release/neargpu-node-agent \
     .data/aws-emulator/9297/ca.pem .data/aws-emulator/9297/emulator_credentials' | tar xf -

   # Forward the Gateway and the emulator, and leave this running
   ssh -N -L 8080:127.0.0.1:8080 -L 9297:127.0.0.1:9297 <user>@<gateway-mac>

   # In a second terminal, in the same folder
   GATEWAY_CLUSTER_TOKEN=<token> ./target/release/neargpu-node-agent standby \
     --gateway-url http://127.0.0.1:8080 --node-id <name> --vram-mb <MiB>
   ```

   Draft models uploaded via `--spec-draft-file` and `--spec-draft-s3-uri` (including `draft-dflash2`) stream automatically the same way. Only files referenced directly by raw filesystem path inside `--extra-arg` need to exist on the worker's disk.

   A provider without an endpoint URL wakes any idle standby Mac, and prefers the one whose node id equals the provider id. To choose the Mac per session, give each one its own provider and deployment, and ask for `<model>@<provider>` ([how to pick one](./harnesses.md#option-a-interactive-model-picker-modelidproviderid)).

<!-- prettier-ignore -->
> [!NOTE]
> While idle, `neargpu-node-agent standby` uses `0 MB` of Metal GPU memory and sends `20s` WebSocket `Ping` keepalives. When a coding request arrives, the Gateway wakes `llama-server` over the WebSocket, streams SSE tokens back, and sends `StopEngine` once `idleTimeoutSec` elapses. If the standby Mac is asleep, disconnected, or saturated past `maxConcurrentPerWorker`, the Gateway automatically fails over or scales out (`1 -> maxReplicas`) across `fallbackProviderIds`.

### Cluster multiple Thunderbolt-connected Macs into one unified gang (`gang://`)

When a model's memory footprint exceeds any single Mac's unified memory (for example, running a 70B–120B checkpoint across two `64 GB` Macs for `128 GB` combined capacity), cable the Macs directly over Thunderbolt and register a `gang://` provider. `nearGPU` supports both Thunderbolt 3/4 IP Bridge TCP collectives (`ring`, `169.254.x.x`) and macOS 26.2+ Thunderbolt 5 RDMA (`jaccl`, `--rdma-device`) while keeping HTTP/SSE ingress routed solely through Rank `0`'s outbound WebSocket tunnel.

<!-- prettier-ignore -->
> [!IMPORTANT]
> **[Install `mlx-lm` on every Mac](#install-mlx-lm-on-every-mac) to split `--engine mlx` models.** Push the model as an MLX checkpoint directory (`ngpu models push --engine mlx --file <mlx-dir>`). The worker on each Mac then runs `mlx-lm`'s own server and loads only its share of the weights. A single weights file, such as a `.gguf`, is not split: if `--vram-mb` exceeds Mac 0's memory, the start fails and the Gateway uses `--fallback-providers` instead of exhausting Mac 0's memory. If a model fits on a single Mac, join each Mac as its own standby node so two requests can run in parallel.

1. Assign static link-local Thunderbolt Bridge addresses on each Mac (for example, `169.254.10.1` on Mac 0 and `169.254.10.2` on Mac 1), then register a `gang://` provider and push an `--engine mlx` folder (or `--engine mistral-rs` checkpoint) deployment:

   ```bash
   bun run ngpu providers add \
     --id tb-mac-gang \
     --name "Thunderbolt 2-Mac Gang" \
     --kind remote-node \
     --endpoint-url "gang://mac-studio-0,mac-studio-1?transport=auto"

   bun run ngpu models push \
     --id qwen-72b-mlx \
     --engine mlx \
     --file .data/models/Qwen2.5-72B-Instruct-MLX-4bit \
     --s3-uri s3://inference-weights/qwen-72b-mlx-4bit \
     --s3-endpoint-url https://127.0.0.1:9297 \
     --vram-mb 98304

   bun run ngpu deployments create \
     --id dep-qwen-72b-gang \
     --model qwen-72b-mlx \
     --provider tb-mac-gang \
     --fallback-providers local-aws-emulator \
     --idle-timeout 300
   ```

   If one of the Macs also runs the Gateway, name it first. The first Mac (Mac 0) sends all replies.

2. Join each Mac to the Gateway, passing `--peer-addr` for the Thunderbolt Bridge IP and optional `--rdma-device` on Thunderbolt 5 Macs with RDMA enabled. For `--vram-mb`, use what `llama-server --list-devices` prints on that Mac. Together, the Macs need at least the model's `--vram-mb`:

   ```bash
   # On Mac 0 (Rank 0 head node; omit --rdma-device on Thunderbolt 3/4 Macs to auto-select TCP ring)
   bun run ngpu node join \
     --gateway-url http://<gateway-host>:8080 \
     --cluster-token local-dev-cluster-token \
     --node-id mac-studio-0 \
     --vram-mb 53084 \
     --peer-addr 169.254.10.1 \
     --rdma-device rdma_en2

   # On Mac 1 (Rank 1 headless collective follower)
   bun run ngpu node join \
     --gateway-url http://<gateway-host>:8080 \
     --cluster-token local-dev-cluster-token \
     --node-id mac-studio-1 \
     --vram-mb 53084 \
     --peer-addr 169.254.10.2 \
     --rdma-device rdma_en2
   ```

3. Run `bun run ngpu fleet` to confirm both Macs report their Thunderbolt `peer=` address and `rdma=` status. When idle timeout elapses—or if any gang member disconnects or its engine stops mid-session—the Gateway fences and unloads every rank atomically so surviving Macs never leak unified memory. The next request starts the gang again.

#### Install `mlx-lm` on every Mac

The worker needs a Python that has `mlx-lm` 0.32 or later. Install the same version on every Mac. It takes Python 3.11 or later, and the one that comes with macOS is older:

```bash
python3.11 -m venv ~/.venvs/mlx
sfw ~/.venvs/mlx/bin/pip install "mlx-lm>=0.32"

# In the shell that runs `ngpu node join`; without it, the worker uses `python3`
export MLX_PYTHON_BIN=~/.venvs/mlx/bin/python
```

What to expect from this engine:

- **It can split most large model families,** among them DeepSeek V3, GLM 4 MoE, gpt-oss, Kimi K2 and K3, Llama, MiniMax, Mistral and Qwen 2 to 3.5. With any other, the start fails with `The model does not support tensor parallelism`.
- **It needs a fast cable.** By default the Macs compute every layer together and exchange data for each of them. On a slow connection, pass `--extra-arg=--pipeline` when you push the model. Each Mac then gets its own layers and sends far less, but the Macs take turns, so the second one adds memory and no speed.
- **`--context-length` does not limit prompts.** It is the longest reply for requests that name no limit. The server also keeps the last ten conversations in memory, whatever their size. `--extra-arg=--prompt-cache-bytes=8GB` sets a limit.
- **It answers `/v1/chat/completions` but not `/v1/messages`.**
- **It keeps one CPU core busy on every Mac except Mac 0** for as long as the model is loaded.
- **The Macs connect to each other without a password or encryption,** at their `--peer-addr`. Use a direct cable, or a network that you trust.

#### Use your own runner instead

To split models with a program of your own, set `MLX_DISTRIBUTED_BIN` on every Mac in the shell that runs `ngpu node join`. When a request wakes the gang, the worker on each Mac starts it with `--model <weights path> --alias <model id>`, then the model's `extraArgs`, then:

| Mac        | Last arguments                   |
| :--------- | :------------------------------- |
| Mac 0      | `--host 127.0.0.1 --port <port>` |
| Other Macs | `--headless-worker`              |

The worker exports `MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_DISTRIBUTED_BACKEND` (`ring` or `jaccl`), `MLX_HOSTFILE`, `JACCL_COORDINATOR`, `MLX_JACCL_COORDINATOR`, and (when `jaccl` is negotiated) `MLX_IBV_DEVICES` pointing to a standalone `N x N` RDMA interface matrix JSON file. Mac 0 must answer `GET /health` within `180` seconds (`ENGINE_READY_TIMEOUT_SEC`).

Thunderbolt 5 RDMA has to be turned on once on each Mac: start up in Recovery, run `rdma_ctl enable` in Terminal, and restart. `ibv_devices` then lists the interface names to pass as `--rdma-device`.

For `--engine mistral-rs`, the worker writes a rank-specific `RING_CONFIG` JSON file (`master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, `world_size`, offsetting `port` by `world_size` so Mac 0's ring data port never collides with `master_port`) and sets `MISTRALRS_NO_NCCL=1`.

### Opt-in Splash engine on a single Apple Silicon Mac (`--engine splash`)

`llama-server` remains the default cross-platform engine, and you can opt into Splash (`incoai/splash` on M3 and newer Macs, or its M1/M2 port on M1 and M2 Macs) per model on a single-Mac standby worker by passing `--engine splash` on `ngpu models push` or `ngpu models update`.

When a request wakes an `--engine splash` deployment, `neargpu-node-agent` resolves `SPLASH_BIN` (defaulting to `/opt/homebrew/bin/splash` or `splash`), creates `<WORKER_CACHE_DIR>/splash-cache` with `0700` permissions, and starts `splash serve` with the synced weights as `--model-dir`, the model ID as its served name, `--persistent-cache` with `--cache-dir` set to that folder, `--decode-gap 5000`, `--strict-thinking auto`, `--max-context`, any S3-synced `--draft-model`, and any custom `--extra-arg` values.

Three things differ from `llama-server`:

- **Splash needs a draft model for every model it serves, and it has to be a folder.** The folder holds `config.json` and `.safetensors` weights. A `.gguf` draft made for `llama-server` does not work, and the worker refuses it. Upload the folder with `--spec-draft-file <folder>`. If you attach no draft, Splash uses the one published for that model family, but only if it is already in the Hugging Face cache of the user who runs the worker.
- **`llama-server` flags do not carry over.** Splash exits when it gets a flag it does not know, so clear or replace the model's `--extra-arg` values when you switch. `--reasoning-effort low` exists in both. To keep no prompt cache on disk, pass `--extra-arg=--no-persistent-cache`.
- **`--context-length` is a limit per request,** not a pool that all requests share.

<!-- prettier-ignore -->
> [!NOTE]
> First startup after a macOS or Splash update compiles Metal pipelines and can calibrate Neural Engine splits, so `neargpu-node-agent` waits up to `ENGINE_READY_TIMEOUT_SEC` (default `300` seconds for `splash`, `180` seconds for other engines) for `GET /health`. If that calibration ran while the Mac was busy, Splash repeats it at a later start, which then takes about 45 seconds longer. On idle scale-to-zero, the worker optionally calls `POST /v1/memory/release` when `SPLASH_SOFT_RELEASE=1` is set, then sends `SIGTERM` and waits up to `ENGINE_STOP_GRACE_SEC` (default `12` seconds) before `SIGKILL` so persistent prefix checkpoints flush cleanly to disk. Active tunnelled streams reset `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` (default `300` seconds of silence) on every chunk rather than cutting off after five minutes of wall-clock generation.

```bash
# Switch a registered GGUF or MLX model to Splash, and upload the draft model folder it needs
bun run ngpu models update muse-glimmer \
  --engine splash \
  --context-length 65536 \
  --clear-extra-args \
  --spec-type draft-dflash2 \
  --spec-draft-file .data/models/<draft-folder> \
  --spec-draft-s3-uri s3://inference-weights/<draft-folder>
```

`SPLASH_BIN` is read by the worker, so set it in the shell that runs `ngpu node join` if Splash is not in one of the default places.

### Speculative decoding, LoRA mounting & `imatrix` adaptation (`ngpu adapt`)

Enable zero-draft N-gram speculative decoding (`ngram-mod`), attach S3-backed LoRA `.gguf` adapters, or run domain-calibrated importance-matrix quantization (`llama-imatrix` + `llama-quantize`) gated on `@neargpu/bench` scorecards.

<!-- prettier-ignore -->
> [!NOTE]
> **On a Mac, use shorter drafts for coding agents.** The `16`/`48`/`12` values in the example below suit a model that repeats prompt text word for word. Agents that number the lines they read, such as OpenCode, rarely give it 12 matching tokens in a row, and a Mac pays noticeably for each long draft it rejects. With Muse Glimmer 1.5 30B on an M4 Max, OpenCode-style edits ran at `0.94x` the normal speed with `16`/`48`/`12`, and at `1.34x` with `--spec-ngram-min 4 --spec-ngram-max 12 --spec-ngram-match 5`. Results vary by model, so measure yours. Alternate the two settings request by request, because a Mac slows down as it heats up.
>
> **If the model has its own draft model, use that instead.** Muse Glimmer 1.5 30B has a 1.9 GB DFlash-2 draft model. On the same Mac it ran OpenCode-style edits at `2.1x` the normal speed, and explanations and new code at `1.5x` to `1.7x`, where n-gram drafts barely help. With two requests at once, each ran at `2.0x` to `2.7x`. Adding n-gram drafts was slower than the draft model alone. Upload and attach a DFlash-2 draft model directly through S3 so every worker pulls it automatically: `--spec-type draft-dflash2 --spec-draft-file .data/models/<draft>.gguf --spec-draft-s3-uri s3://inference-weights/<draft>.gguf --spec-draft-max 7 --spec-draft-sampling probabilistic`.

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

To verify the complete 15-stage offline lifecycle (including Better Auth sign-up, `ngpu` CLI operations, `x-cluster-token` enforcement, reverse-WebSocket standby Metal inference, automatic failover to `aws/aws-emulator` EC2, live `opencode run` + `local-polyglot` benchmark, multi-stream `session-replay` across `1,2,4` concurrent streams, `imatrix` adaptation + promotion gate, enriched engine/cached-token/`tok/s` usage telemetry, and idle scale-down to 0) in a single self-cleaning command:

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

`bun run ngpu` starts the worker from the checkout's `target/debug`, else from `target/release`, else from `PATH`. An installed `ngpu` starts it only from `PATH`, in a checkout too. Set `NODE_AGENT_BIN` to choose another one. A machine that only joins as a worker needs `llama-server` (`brew install llama.cpp`) and `sfw cargo build --release -p neargpu-node-agent`, nothing else.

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

After a reboot or a Docker restart, the emulator starts empty. [Seed your models again](#3-download-once--seed-open-weights-model-into-emulated-s3) before the first request, here with `./target/release/neargpu-node-agent seed-s3`.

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
- **Changing or removing a model:** update context length, speculative decoding, or extra engine flags in place with `bun run ngpu models update my-model --context-length 65536` (changes apply on the next worker wake after idle unload), or delete unused entries with `bun run ngpu deployments delete <deploymentId>` and `bun run ngpu models delete <modelId>`.
- **Disk:** a pushed model is stored three times under `.data/`: your download in `models/`, the shards in `s3-overflow/`, and the reassembled file in `worker-cache/`. Keep the `models/` copy while you use the emulator, because you need it to [seed the model again](#3-download-once--seed-open-weights-model-into-emulated-s3) after a restart.
- **Reasoning models:** models that think before answering can spend hundreds of tokens on a one-line reply. Use streaming (`"stream": true`) for long prompts: the Gateway waits up to `UPSTREAM_HEADER_TIMEOUT_SEC` (default `600` seconds) for initial response headers and `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` (default `300` seconds of silence between chunks) while streaming, whereas a non-streaming request only sends headers once the whole reply finishes. Disconnecting a streamed request immediately sends `CancelHttpRequest` over `/internal/tunnel` so the worker frees its generation slot. A request can lower thinking effort with `"reasoning_effort": "low"` when the model's chat template supports levels; to set the default for every request, pass repeatable `--extra-arg` flags on `ngpu models push` or `ngpu models update` (for example, `bun run ngpu models update my-model --extra-arg --reasoning-effort --extra-arg low`).

### Expose the Gateway to your LAN

Everything above listens on localhost. These are the ways to let another machine in:

| Option                                                                                                  | Address for clients                      | Encrypted | What it needs                                                |
| :------------------------------------------------------------------------------------------------------ | :--------------------------------------- | :-------- | :----------------------------------------------------------- |
| [SSH forward](#ssh-forward)                                                                             | `http://127.0.0.1:8080/v1`               | Yes       | Remote Login on this Mac, and an SSH session that stays open |
| [portless](#https-on-the-lan-with-portless)                                                             | `https://ngpu.local/v1`                  | Yes       | portless on this Mac, and its certificate on every client    |
| [Tailscale Serve](#https-with-tailscale-serve)                                                          | `https://<this-mac>.<tailnet>.ts.net/v1` | Yes       | Tailscale on both machines. Also works away from home        |
| [Cloudflare Tunnel](./cloud-deployment.md#option-b--home-mac-gateway-via-cloudflared-cloudflare-tunnel) | `https://gw.example.com/v1`              | Yes       | A domain on Cloudflare. Opens the Gateway to the internet    |
| [Plain HTTP](#plain-http)                                                                               | `http://<this-mac>:8080/v1`              | **No**    | A network you trust                                          |

`fx` accepts plain `http://` only for the machine it runs on, so it works with every option except the last.

#### Close the local defaults first

These steps apply to every option:

1. **Use a random `GATEWAY_CLUSTER_TOKEN`,** as in `.data/stack/env`, and not the one from the quickstart, which anyone can read here. The `/internal/*` worker routes are served on the public listener as well, and this token is all that protects them.
2. **Turn seeding off and revoke the dev key.** With seeding on, the Control Plane creates `operator@local.inference` with the password written in `apps/control-plane/src/server.ts` and seeds `ngpu_sk_local_dev_harness_key_0001` on first boot. Dev-key seeding checks the key hash before inserting, so revoking that key persists across restarts without creating duplicate rows, and setting `export SEED_LOCAL_DEFAULTS=0` in `.data/stack/env` disables local account and catalog seeding altogether and closes sign-up:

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

Only plain HTTP needs the Gateway to listen on the network. For the other options, leave it on `127.0.0.1`.

#### SSH forward

Run this on the client and leave it open:

```bash
ssh -N -L 8080:127.0.0.1:8080 <user>@<this-mac>
```

The client then uses `http://127.0.0.1:8080/v1`, and the key and prompts travel inside the SSH session. A health check and a streamed chat request were verified through such a forward.

- **Remote Login must be on** on this Mac (System Settings → General → Sharing → Remote Login). It gives every allowed user a shell here, which is far more than an API key grants, so restrict it to specific users and prefer this for your own machines.
- **The forward ends when the SSH session does.** Requests fail with connection refused until it is restarted.

#### HTTPS on the LAN with portless

[portless](https://portless.sh) is an open-source proxy that gives local servers HTTPS names. In LAN mode it also announces those names on your network. It needs Node 24 or later. Run this from the repository root:

```bash
sfw npm install -g portless
echo 'export PORTLESS_STATE_DIR="$PWD/.data/portless"' >> .data/stack/env
. .data/stack/env

portless proxy start --lan --unprivileged --https
portless alias ngpu 8080
```

- **No administrator password:** `--unprivileged` lets portless run as you. It listens on port 443, and on port 80 to redirect to HTTPS. Ignore its hint to run `portless trust`, which adds the certificate to the whole system.
- **Its own folder:** LAN mode shows every app of a portless proxy to the network. `PORTLESS_STATE_DIR` keeps this one apart from a portless you use for other work.
- **After a reboot,** load `.data/stack/env` and run the `proxy start` line again. The name and the certificate are still there.

Every client has to trust the certificate. Copy `.data/portless/ca.pem` to it, for example with AirDrop, and add it to a copy of the public certificates (on Linux, those are in `/etc/ssl/certs/ca-certificates.crt`):

```bash
cat /etc/ssl/cert.pem ~/Downloads/ca.pem > ~/.ngpu-ca-bundle.pem

curl --cacert ~/.ngpu-ca-bundle.pem https://ngpu.local/health
SSL_CERT_FILE=~/.ngpu-ca-bundle.pem fx
NODE_EXTRA_CA_CERTS=~/.ngpu-ca-bundle.pem opencode
```

- **Use the combined file for `SSL_CERT_FILE`.** The commands that `fx` runs inherit it, and with `ca.pem` alone, Python tools stop trusting public sites.
- **Keep `ca-key.pem` private.** It can sign a certificate for any website, and every machine that trusts this `ca.pem` would accept it. That is also why these commands trust it per tool and not for the whole system.
- **Stream long replies (`"stream": true`).** portless answers `504` when a reply has not started after 120 seconds, and a reply that is not streamed only starts once it is complete.
- **A second worker needs `TUNNEL_CA_BUNDLE`** set to the path of `ca.pem`. If it loads models from the local emulator, it also needs port `9297`, so use the SSH forward from [section 6](#pool-a-second-mac-over-outbound-websocket-internaltunnel) instead.

Verified with portless 0.19.0 on one Mac: `fx` with tool calls and OpenCode over its network address, and a streamed 32,000-token prompt whose answer started after 200 seconds.

#### HTTPS with Tailscale Serve

[Tailscale Serve](https://tailscale.com/docs/features/tailscale-serve) publishes the Gateway inside your private Tailscale network (tailnet). Clients need no extra certificate.

1. Install Tailscale on both machines and sign in to the same tailnet. Pick one where everybody may reach the Gateway. A machine can only be connected to [one tailnet at a time](https://tailscale.com/docs/features/client/fast-user-switching).
2. In the admin console, turn on [MagicDNS and HTTPS certificates](https://tailscale.com/docs/how-to/set-up-https-certificates). The names of the machine and the tailnet then appear in public certificate logs.
3. On this Mac, run:

   ```bash
   tailscale serve --bg 8080
   tailscale serve status
   ```

Clients use `https://<this-mac>.<tailnet>.ts.net/v1`. Sharing resumes after a reboot, and `tailscale serve reset` ends it. Do not use `tailscale funnel`, which opens the Gateway to the whole internet.

These steps follow the Tailscale documentation and have not been run against the Gateway yet.

#### Plain HTTP

Restart the Gateway with `GATEWAY_PUBLIC_ADDR=0.0.0.0:8080`. The Control Plane and the internal listener stay on localhost. The standby node reconnects by itself; a warm model is dropped and reloads on the next request.

Clients then use `http://<this-mac>:8080/v1` with their key (see [`docs/harnesses.md`](./harnesses.md)). The key and prompts cross the network unencrypted, so use this on a trusted network only. This layout was verified with the seeded local catalog present on first start.

---

## Troubleshooting

- **`seed-s3` fails with connection refused on `:9297`:** Ensure Docker is running and `bun run emulator:up` shows `neargpu-aws-emulator` healthy.
- **`aws/aws-emulator` container restarted and TLS fails:** Restarting the container without `.data/aws-emulator` volume persistence regenerates `ca.pem` and `emulator_credentials`. Always start via `bun run emulator:up` so `.data/aws-emulator/9297/` stays mounted in the workspace.
- **The first request for a large model fails with `timed out waiting for`:** loading took longer than the Gateway waits (`STANDBY_SPAWN_TIMEOUT_SEC`, 300 seconds). The worker gives up the start but goes on downloading. Once its log says `finished concurrent S3`, send the request again.
- **A request fails with `standby node '<node-id>' failed: the engine stopped`:** the engine on that machine crashed, or the system ended it because memory ran out. The text in brackets says how it ended, and the worker's log has the lines before that. The next request starts the engine again.
- **Replacing the default model locally:** Seed your new `.gguf` and update `qwen-coder` in place with `bun run ngpu models update qwen-coder --file <path.gguf> --s3-uri s3://inference-weights/<file>.gguf --s3-endpoint-url https://127.0.0.1:9297` (or set `DEFAULT_MODEL_S3_URI` before starting `control-plane` on a fresh database).
- **`ngpu login --sign-up` fails with `User already exists`:** the email is `operator@local.inference`, which local seeding creates. Sign up with another email.
- **The Control Plane stops with `The database in … is in use by another Control Plane`:** the built-in database works for one Control Plane at a time, and two would destroy it. `lsof .data/pglite/control-plane.lock` shows the one that is running. Stop that one, and leave the file alone, because it is what keeps the two apart. To run another one beside it, set `DATABASE_URL` to another folder. If both need the same accounts, give them a PostgreSQL database at Neon instead (`postgresql://…`).
- **The Control Plane stops with `Missing secrets`:** it runs with `SEED_LOCAL_DEFAULTS=0`, but `BETTER_AUTH_SECRET` or `INTERNAL_CONTROL_SECRET` isn't set. Load `.data/stack/env` before you start it.
- **`ngpu login --sign-up` fails with `Sign-up is closed`:** the Control Plane runs with `SEED_LOCAL_DEFAULTS=0` and has an account already. Sign in with that one, or start the Control Plane with `ALLOW_SIGN_UP=1` for as long as you sign up.
- **`sfw cargo build` fails with `SSL certificate problem: unable to get local issuer certificate`:** cargo does not trust the firewall's certificate for `index.crates.io`. Run the build as `sfw sh -c 'CARGO_HTTP_CAINFO="$SSL_CERT_FILE" exec cargo build --workspace'`, which keeps the dependency checks on.
- **Another machine cannot reach the Gateway on `:8080`:** it listens on `127.0.0.1` unless `GATEWAY_PUBLIC_ADDR` says otherwise. Follow [Expose the Gateway to your LAN](#expose-the-gateway-to-your-lan).
- **`fx` stops with `base_url uses https, or http only for localhost, 127.0.0.1, or [::1]`:** the address is plain HTTP to another machine. Use one of the other options in [Expose the Gateway to your LAN](#expose-the-gateway-to-your-lan).
- **`fx` repeats `Connection lost · retrying`, or OpenCode reports `SELF_SIGNED_CERT_IN_CHAIN`:** the client does not trust the portless certificate. Set `SSL_CERT_FILE` or `NODE_EXTRA_CA_CERTS` as shown in [HTTPS on the LAN with portless](#https-on-the-lan-with-portless).
- **A long OpenCode session stalls for minutes, or the worker log shows `Context size has been exceeded`:** OpenCode may be sending the whole conversation a second time to summarize it in the background. [Turn off background summaries](./harnesses.md#turn-off-background-summaries).
