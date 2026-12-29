# Coding Harness Integration Guide (`OpenCode`, `Pi`, `fx`)

The Rust Scale-to-Zero Gateway exposes drop-in **OpenAI Chat Completions (`/v1/chat/completions`)** and **Anthropic Messages (`/v1/messages`)** endpoints designed specifically for interactive multi-turn coding harnesses:

- **Cold-start immunity:** Streaming requests opened while `scale = 0` immediately receive `200 OK` SSE `: keepalive` frames while the GPU node boots and loads weights, preventing client socket timeouts.
- **Sticky KV cache affinity:** `crates/gateway` hashes `model + system + tools + messages[0..2]` (`compute_prefix_hash`) and routes subsequent turns of the same coding session to the same warm worker slot (`llama-server --cache-reuse`, Apple Silicon `splash serve --persistent-cache` across scale-to-zero cycles, or sharded `mlx-lm` / `mistral-rs` gangs).
- **Grammar-constrained tool calls:** `llama-server` launches with `--jinja` enabled (`toolCallGrammar: true`) and `splash`, `mlx-lm`'s server, and `mistral-rs` preserve structured OpenAI tool schemas so open-weights models (`Qwen3-Coder`, `Qwen3-Instruct`, `DeepSeek`, `GLM`) emit valid JSON tool invocations.

---

## Prerequisite: Obtain Your Scoped `ngpu_sk_...` Key

- **Local Development (`bun run control-plane:start`):**
  A ready-to-use key is automatically seeded:
  ```bash
  export NGPU_API_KEY="ngpu_sk_local_dev_harness_key_0001"
  ```
- **Production / Custom Deployments:**
  Issue a key scoped to your deployed models via `POST /api/v1/keys` (see [`docs/cloud-deployment.md`](./cloud-deployment.md#6-register-providers-local-first-failover-topologies--keys-bun-run-ngpu)):
  ```bash
  export NGPU_API_KEY="ngpu_sk_<your-issued-key>"
  ```

In all examples below, replace `http://127.0.0.1:8080` with your deployed Gateway HTTPS URL (e.g., `https://gw.example.com`) when running against cloud GPUs. From another machine on your network, use the address of the option you chose in [Expose the Gateway to your LAN](./local-development.md#expose-the-gateway-to-your-lan).

---

## 1. OpenCode (`opencode`)

This repository ships a ready-to-use [`opencode.json`](../opencode.json) at the project root using `@ai-sdk/openai-compatible`:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "model": "neargpu/qwen-coder",
  "compaction": {
    "background": false
  },
  "provider": {
    "neargpu": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "nearGPU",
      "options": {
        "baseURL": "http://127.0.0.1:8080/v1",
        "apiKey": "{env:NGPU_API_KEY}"
      },
      "models": {
        "qwen-coder": {
          "name": "Qwen3 4B Instruct (Local Metal / Scale-to-Zero)",
          "tool_call": true,
          "limit": {
            "context": 32768,
            "output": 8192
          }
        }
      }
    }
  }
}
```

### Usage

To use this provider across **all** repositories on your machine, copy the `"provider"` and `"compaction"` blocks into `~/.config/opencode/opencode.json`.

Run interactively or one-shot:

```bash
export NGPU_API_KEY="ngpu_sk_local_dev_harness_key_0001"

# Interactive TUI session (wakes GPU on first prompt if scaled to zero)
opencode

# Non-interactive single task
opencode run -m neargpu/qwen-coder "Summarize crates/gateway/src/coordinator.rs"
```

### Turn off background summaries

OpenCode 2.3.1 and newer writes the summary of a long session ahead of time, as a second request that contains the whole conversation. On a single `llama-server` this causes two problems:

- **The engine rereads your session.** The summary request takes over the slot that holds the conversation, so your next message is processed from the first token again. On a long session that can take minutes.
- **Both requests share the `--context-length` pool.** Once they no longer fit together, the worker log shows `Context size has been exceeded` and OpenCode keeps retrying.

With a 131,072-token window the summary starts at about 50,000 tokens, and earlier with a smaller window. The `opencode.json` in this repository turns this off, so OpenCode writes the summary only when the session gets close to its limit. If you use your own file, add the same block:

```json
{
  "compaction": {
    "background": false
  }
}
```

The setting applies to every model you use with that file, not only to nearGPU.

---

## 2. Pi (`@mariozechner/pi-coding-agent`)

A ready-to-copy template is provided in [`configs/pi-models.json`](../configs/pi-models.json):

```bash
mkdir -p ~/.pi/agent
cp configs/pi-models.json ~/.pi/agent/models.json
```

Contents of `~/.pi/agent/models.json`:

```json
{
  "$schema": "https://pi.dev/schemas/models.schema.json",
  "providers": {
    "neargpu": {
      "name": "nearGPU",
      "baseUrl": "http://127.0.0.1:8080/v1",
      "api": "openai-completions",
      "apiKey": "$NGPU_API_KEY",
      "models": [
        {
          "id": "qwen-coder",
          "name": "Qwen3 4B Instruct (Scale-to-Zero)",
          "contextWindow": 32768,
          "maxTokens": 8192,
          "input": ["text"],
          "cost": {
            "input": 0,
            "output": 0,
            "cacheRead": 0,
            "cacheWrite": 0
          }
        }
      ]
    }
  }
}
```

### Usage

```bash
export NGPU_API_KEY="ngpu_sk_local_dev_harness_key_0001"
pi --provider neargpu --model qwen-coder
```

---

## 3. `fx` Harness

Copy [`configs/fx-settings.json`](../configs/fx-settings.json) to `~/.fx/settings.json`:

```bash
mkdir -p ~/.fx
cp configs/fx-settings.json ~/.fx/settings.json
```

Contents of `~/.fx/settings.json`:

```json
{
  "provider": "neargpu",
  "providers": {
    "neargpu": {
      "protocol": "openai-chat-completions",
      "base_url": "http://127.0.0.1:8080/v1",
      "auth": {
        "type": "bearer",
        "env": "NGPU_API_KEY"
      },
      "model_metadata": {
        "qwen-coder": {
          "context_window": 32768,
          "max_output_tokens": 8192,
          "supports_tool_use": true
        }
      }
    }
  },
  "models": {
    "neargpu": "qwen-coder"
  }
}
```

### Usage

```bash
export NGPU_API_KEY="ngpu_sk_local_dev_harness_key_0001"
fx
```

### From another machine

`fx` accepts plain `http://` only for `localhost`, `127.0.0.1` and `[::1]`. With a LAN address such as `http://192.168.1.20:8080/v1` it stops with:

```text
base_url uses https, or http only for localhost, 127.0.0.1, or [::1]
```

Set `base_url` to the address of an SSH forward, portless or Tailscale Serve instead ([how to set these up](./local-development.md#expose-the-gateway-to-your-lan)). With portless, `fx` also has to trust its certificate:

```bash
SSL_CERT_FILE=~/.ngpu-ca-bundle.pem fx
```

---

## 4. Anthropic Messages API (`/v1/messages`) Clients

`crates/gateway` also proxies `/v1/messages` and `/v1/messages/count_tokens` directly to `llama-server` and `splash serve` native Anthropic Messages endpoints while authenticating `x-api-key` (or `Authorization: Bearer`) and holding cold-start SSE streams open (`--engine mlx` folders run on `mlx-lm`'s server, which serves `/v1/chat/completions` only).

Any SDK or CLI tool that speaks the Anthropic Messages protocol can connect using:

```bash
export ANTHROPIC_BASE_URL="http://127.0.0.1:8080"
export ANTHROPIC_API_KEY="ngpu_sk_local_dev_harness_key_0001"
```

---

## 5. Targeting Specific GPU Backends (`model@provider`, Key Pinning & Headers)

When a single catalog model (`qwen-coder`) is deployed across multiple GPU backends—for example, a standby Mac Studio over `/internal/tunnel` alongside AWS EC2 or RunPod—you can route sessions explicitly without registering duplicate catalog models.

The Gateway resolves the target provider in deterministic precedence order:

1. **Inline `model@provider` selector** (`"model": "qwen-coder@mac-studio"`)
2. **`x-ngpu-provider` request header** (`x-ngpu-provider: runpod-prod`)
3. **API key's pinned `providerId`** (`POST /api/v1/keys` with `"providerId": "mac-studio"`)
4. **Default deployment topology** (ordered primary → fallback failover)

### Option A: Interactive `/model` Picker (`<modelId>@<providerId>`)

`GET /v1/models` automatically advertises both the base catalog ID (`qwen-coder`) and every authorized `<modelId>@<providerId>` target configured across your deployments (`qwen-coder@mac-studio`, `qwen-coder@aws-ec2`, `qwen-coder@runpod-prod`). The Gateway strips `@<providerId>` before forwarding `"model": "qwen-coder"` to `llama-server`, so you can switch backends directly from the CLI or `/model` picker:

```bash
# Run against your standby Mac Studio
opencode run -m neargpu/qwen-coder@mac-studio "Refactor crates/gateway/src/proxy.rs"

# Run the exact same catalog model on cloud GPUs
pi --provider neargpu --model qwen-coder@runpod-prod
```

### Option B: Pinning Different Harnesses via Dedicated `ngpu_sk_...` Keys

To have `OpenCode` always target your standby Mac while `Pi` spins up cloud GPUs concurrently—without changing model IDs in either harness config—issue separate keys with `providerId` set (or restrict `allowedModels` to `["qwen-coder@mac-studio"]` for strict enforcement):

```bash
# Key 1: defaults bare `qwen-coder` requests to `mac-studio`
bun run ngpu keys create \
  --name opencode-mac \
  --models qwen-coder \
  --provider mac-studio

# Key 2: defaults bare `qwen-coder` requests to `runpod-prod`
bun run ngpu keys create \
  --name pi-cloud \
  --models qwen-coder \
  --provider runpod-prod
```

_(Automation scripts can also call `POST /api/v1/keys` directly with `{"name": "opencode-mac", "allowedModels": ["qwen-coder"], "providerId": "mac-studio"}`; see [`api-reference.md`](./api-reference.md#post-apiv1keys).)_

Warm worker pools in the Gateway are isolated per `(modelId, providerId)`, so both harnesses run concurrently against their respective GPUs without cross-routing. If you join multiple standby Macs via `ngpu node join --node-id <nodeId>`, set `"endpointUrl": "node://<nodeId>"` when registering each `"remote-node"` provider to bind each provider ID strictly to its corresponding Mac.

### Option C: Per-Request `x-ngpu-provider` Header

SDK clients and scripts can keep `"model": "qwen-coder"` and select a backend per HTTP call:

```bash
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $NGPU_API_KEY" \
  -H "x-ngpu-provider: mac-studio" \
  -d '{
    "model": "qwen-coder",
    "stream": true,
    "messages": [{"role": "user", "content": "Reply with PONG."}]
  }'
```

---

## 6. Tuning Models & Deployments for Agentic Coding Loops

When registering models (`ngpu models push` / `ngpu models update`) and deployments (`ngpu deployments create`) for heavy multi-file coding sessions, tune these five settings:

1. **`idleTimeoutSec` (`600`–`900` seconds recommended):**
   Agentic harnesses pause between turns while running local `cargo test` builds, linters, or waiting for developer review. Setting `--idle-timeout` to `600`–`900` (10–15 minutes) keeps the GPU worker and its in-VRAM KV cache warm throughout an active coding task, then terminates the instance automatically once you step away. On Apple Silicon standby workers running `--engine splash`, persistent prefix checkpoints flush to `<WORKER_CACHE_DIR>/splash-cache` on graceful `SIGTERM` so warm prefix reuse survives even after scale-to-zero.
2. **`engineConfig.contextLength` (`32768`–`65536+`):**
   Coding harnesses inject system instructions, tool JSON schemas, and multi-turn file reads that regularly exceed `16k` tokens. Ensure `--context-length` matches the limit configured in your harness (`32768` for 4B–8B local models; `65536`–`131072` for 30B+ deployments with sufficient VRAM). On `llama-server`, `--context-length` sizes one shared pool across all concurrent slots; on `splash`, it sets the per-request ceiling; on `mlx-lm`'s server, it sets `--max-tokens` for replies while `--extra-arg=--prompt-cache-bytes=8GB` bounds cached conversation memory. You can adjust an existing model in place without re-uploading weights via `bun run ngpu models update qwen-coder --context-length 65536` (applied on the next worker wake).
3. **`engineConfig.cacheReuseTokens` (`256` default):**
   Controls `llama-server --cache-reuse <N>`, enabling KV cache prefix reuse even when middle chunks shift slightly during context compaction and pairing with the Gateway's sticky prefix-hash router to keep multi-turn time-to-first-token (TTFT) under ~100 ms. Inspect live cache efficiency with `bun run ngpu usage --model qwen-coder`.
4. **Reasoning effort & custom engine flags (`--extra-arg`):**
   Thinking models can spend hundreds of reasoning tokens before emitting a short tool call. Pass repeatable `--extra-arg` flags on `ngpu models push` or `ngpu models update` (for example, `bun run ngpu models update qwen-coder --extra-arg --reasoning-effort --extra-arg low`) to set model-wide defaults.
5. **Streaming timeouts, error framing & instant slot cancellation:**
   Always keep `"stream": true` enabled in harnesses (the default in `OpenCode`, `Pi`, and `fx`). The Gateway waits up to `UPSTREAM_HEADER_TIMEOUT_SEC` (default `600s`) for initial headers, resets `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` (default `300s` of silence) on every chunk, and emits an endpoint-native SSE error event (without `[DONE]`) if an engine refuses a wake request or stops mid-reply so harnesses never mistake a broken stream for a finished answer. When you abort a turn in your harness, the Gateway immediately sends `CancelHttpRequest` over `/internal/tunnel` so the worker stops generating and frees its slot right away.
