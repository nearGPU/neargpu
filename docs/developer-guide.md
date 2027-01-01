---
title: Running scale-to-zero GPU inference from coding agents to hybrid cloud fleets
description: Connect OpenAI-compatible and Anthropic-compatible coding agents to on-demand Apple Silicon Metal and cloud GPUs with nearGPU.
nav_title: Developer guide
---

nearGPU (`ngpu`) serves open-weights models over standard OpenAI (`/v1/chat/completions`) and Anthropic (`/v1/messages`) HTTP endpoints while keeping GPU memory and cloud compute at zero when idle. On the first request, the Rust gateway holds the client stream open, wakes a local Metal process or cloud GPU container, streams tokens back, and reclaims the GPU automatically after an idle timeout.

This guide walks through four progressive levels of adoption so you can stop at the depth your role requires. You start as an application developer connecting a coding harness to an existing endpoint, progress to running an offline stack on one machine, pool a secondary Mac with automatic cloud GPU spillover, and finish by gating speculative decoding and custom quantizations against compiler-verified benchmarks.

## Example

As an example, we will take a `qwen-coder` coding deployment from a single client configuration up to a benchmark-gated hybrid fleet across four progressive stages:

1. **Step 1 (Harness user):** Point `OpenCode`, `Pi`, `fx`, or any OpenAI SDK client at a `nearGPU` gateway and verify cold-start keepalives and warm KV cache hits.
2. **Step 2 (Local developer):** Run the offline scale-to-zero loop on one workstation with `aws/aws-emulator` so large models free unified memory automatically after idle periods.
3. **Step 3 (Platform operator):** Pool a spare Apple Silicon Mac over an outbound WebSocket tunnel and configure automatic cloud GPU failover when local capacity sleeps or saturates.
4. **Step 4 (ML systems engineer):** Enable zero-draft N-gram speculative decoding, run domain-calibrated `imatrix` quantization, and block accuracy regressions with `@neargpu/bench`.

All commands below run from the repository root (`package.json`, `crates/gateway`, `crates/node-agent`, `packages/cli`, and `packages/bench`). On operator laptops or remote standby worker hosts without a checkout, you can also install the published binaries directly with `brew install neargpu/tap/ngpu` (macOS Apple Silicon) or `npm install -g @neargpu/cli` + `cargo install neargpu-gateway neargpu-node-agent` (see [`releasing.md`](./releasing.md)).

### Step 1: Connect a coding agent to a running gateway (harness user)

If a teammate or platform administrator already runs a `nearGPU` gateway and gave you a gateway URL plus an `ngpu_sk_...` API key, you do not need Rust, Docker, or GPU drivers on your laptop. Export `NGPU_API_KEY` and point your coding agent at `/v1`.

```json filename="opencode.json"
{
  "$schema": "https://opencode.ai/config.json",
  "model": "neargpu/qwen-coder",
  "compaction": { "background": false },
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
          "name": "Qwen Coder (Scale-to-Zero)",
          "tool_call": true,
          "limit": { "context": 32768, "output": 8192 }
        }
      }
    }
  }
}
```

Run a prompt with your scoped key:

```bash
export NGPU_API_KEY="ngpu_sk_local_dev_harness_key_0001"
opencode run -m neargpu/qwen-coder "Explain Cargo workspace features in three bullets."
```

When you send your first request after a quiet period, or if you request a model ID that your key does not allow, two common behaviors appear:

- **Cold-start pause before the first token:** Unlike an always-on API, a scaled-to-zero deployment takes several seconds to load weights onto the GPU before tokens arrive. Non-streaming HTTP clients set to aggressive 3-second timeouts will abort early.
- **Model scope rejection (`HTTP 403`):** Each `ngpu_sk_...` key carries an `allowedModels` list. Requesting an unauthorized model returns `{"error":"API key is not authorized for model '...'"}`.

To inspect authorized models and observe what the gateway sends during a cold wake, query `/v1/models` and stream a raw Server-Sent Events (SSE) request with `curl -N`:

```bash
curl -s http://127.0.0.1:8080/v1/models \
  -H "Authorization: Bearer $NGPU_API_KEY"

curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer $NGPU_API_KEY" \
  -d '{
    "model": "qwen-coder",
    "stream": true,
    "messages": [{"role": "user", "content": "Reply with READY."}]
  }'
```

During a cold wake, the gateway responds `200 OK` right away and emits SSE comment frames every `1.5` seconds so proxies and coding harnesses keep the socket open until token deltas begin:

```text
: keepalive waking private gpu worker

: keepalive loading model weights

data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"READY"}}]}
data: [DONE]
```

Send the exact same `curl` command a second time while the worker is warm. Because the gateway hashes conversation prefixes onto sticky worker slots (`--cache-reuse`), the warm response returns in under `100 ms` with zero `: keepalive` frames.

### Step 2: Run the offline scale-to-zero stack on one machine (local developer)

If you develop on a single Apple Silicon Mac or Linux GPU workstation, you can run the entire control plane, gateway, and emulated S3/EC2 lifecycle locally without external cloud accounts. Start the local AWS emulator, seed a `.gguf` model once, and boot the three local processes.

```bash
# Terminal 1: Start emulated S3 + EC2 (:9297), seed weights, and start Control Plane (:3001)
bun run emulator:up
AWS_ENDPOINT_URL=https://127.0.0.1:9297 ./target/debug/neargpu-node-agent seed-s3 \
  .data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf
bun run control-plane:start
```

```bash
# Terminal 2: Start the Rust scale-to-zero Gateway (:8080)
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
S3_ENDPOINT_URL=https://127.0.0.1:9297 \
GATEWAY_CLUSTER_TOKEN=local-dev-cluster-token \
GATEWAY_PUBLIC_CONTROL_URL=http://127.0.0.1:8080 \
  ./target/debug/neargpu-gateway
```

```bash
# Terminal 3: Bridge emulated EC2 instances to local GPU processes
AWS_ENDPOINT_URL=https://127.0.0.1:9297 \
GATEWAY_CLUSTER_TOKEN=local-dev-cluster-token \
  ./target/debug/neargpu-local-reconciler
```

The default development deployment uses a 10-minute (`600` second) idle window. On a 32 GB or 64 GB laptop where you also run Docker containers and `cargo build`, holding 18 GB of unified memory for 10 minutes after every quick question can still pressure system memory.

Authenticate the `ngpu` operator CLI (which writes credentials to `~/.config/neargpu/config.json` with `0600` file permissions) and register a fast-unloading deployment with a 60-second idle timeout:

```bash
bun run ngpu login \
  --control-plane-url http://127.0.0.1:3001 \
  --gateway-url http://127.0.0.1:8080 \
  --cluster-token local-dev-cluster-token \
  --email dev@local.inference \
  --password "local-dev-strong-password" \
  --sign-up

bun run ngpu models push \
  --id qwen-fast-unload \
  --s3-uri s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  --vram-mb 4096 \
  --skip-seed

bun run ngpu deployments create \
  --id dep-qwen-fast-unload \
  --model qwen-fast-unload \
  --provider local-aws-emulator \
  --idle-timeout 60
```

Verify the live worker lifecycle before and after the 60-second idle window using `ngpu fleet`:

```bash
bun run ngpu fleet
# While active:
# Warm workers: 1 | Standby nodes: 0 | Cloud machines: 1
#   [worker]  wrk-7f2c... model=qwen-fast-unload inFlight=0 idleMs=12400 url=http://127.0.0.1:52144
#   [cloud]   i-4b8e... provider=local-aws-emulator state=ready model=qwen-fast-unload worker=wrk-7f2c...

# After 60 seconds of zero traffic:
bun run ngpu fleet
# Warm workers: 0 | Standby nodes: 0 | Cloud machines: 0
```

The `llama-server` process exits cleanly and returns unified GPU memory to zero until your next prompt. For an even lighter single-Mac setup that skips `neargpu-local-reconciler` and joins the local Mac directly over `/internal/tunnel` (with optional LAN sharing over SSH, `portless`, or Tailscale Serve), see [Single Mac as Gateway and Worker](./local-development.md#8-single-mac-as-gateway-and-worker-standby-tunnel-no-reconciler). You can also tune context length, speculative decoding, or custom engine flags in place without re-uploading weights via `bun run ngpu models update qwen-fast-unload --context-length 65536 --extra-arg --reasoning-effort --extra-arg low` (changes apply on the next wake after idle unload).

### Step 3: Pool a secondary Mac and spill over to cloud GPUs (platform operator)

Once multiple developers share `nearGPU`, running inference on the same laptop as your editor no longer scales. You can dedicate a spare Mac Studio or Mac mini on your LAN or Tailscale network as a zero-inbound-port standby worker via `/internal/tunnel`.

```bash
# On your workstation: register a standby pool and bind a deployment to it
bun run ngpu providers add \
  --id office-mac-pool \
  --name "Office Mac Studio Standby Pool" \
  --kind remote-node

bun run ngpu deployments create \
  --id dep-team-coder \
  --model qwen-fast-unload \
  --provider office-mac-pool \
  --max-replicas 1 \
  --max-concurrent 2 \
  --idle-timeout 300
```

```bash
# On the secondary Mac: dial outbound over WebSocket (0 MB idle GPU usage)
bun run ngpu node join \
  --gateway-url http://<gateway-host>:8080 \
  --cluster-token local-dev-cluster-token \
  --node-id mac-studio-01 \
  --vram-mb 65536
```

This local-only topology breaks in two predictable situations: if the secondary Mac goes to sleep (or loses Wi-Fi), requests fail with `HTTP 502` (`no connected standby remote-node has >= 4096 MiB VRAM available`), and if three developers send concurrent long-context prompts when `--max-concurrent` is `2`, a single standby node saturates.

To make capacity resilient without paying for idle cloud GPUs, register an on-demand cloud provider (such as RunPod, AWS EC2, Akash Network, OpenStack Nova/Ironic, or Prime Intellect — see the per-provider setup guides in [`cloud-deployment.md`](./cloud-deployment.md#6-register-providers-local-first-failover-topologies--keys-bun-run-ngpu)) backed by zero-egress Cloudflare R2 storage and pass it in `--fallback-providers`:

```bash
bun run ngpu providers add \
  --id runpod-burst \
  --name "RunPod Burst Pool" \
  --kind runpod \
  --endpoint-url https://api.runpod.io/v2 \
  --region global \
  --api-key "<RUNPOD_API_KEY>" \
  --s3-endpoint-url "https://<account-id>.r2.cloudflarestorage.com" \
  --s3-region auto \
  --s3-access-key-id "<R2_READONLY_KEY>" \
  --s3-secret-access-key "<R2_READONLY_SECRET>"

bun run ngpu deployments create \
  --id dep-team-hybrid \
  --model qwen-fast-unload \
  --provider office-mac-pool \
  --fallback-providers runpod-burst \
  --instance-type "NVIDIA L40S" \
  --max-replicas 3 \
  --max-concurrent 2 \
  --idle-timeout 300
```

If you don't have the accounts and keys for this yet, [Your First Rented GPU](./first-rented-gpu.md) shows step by step how to get them.

<!-- prettier-ignore -->
> [!NOTE]
> Provider credentials posted to `/api/v1/providers` are encrypted at rest in PostgreSQL using WebCrypto AES-256-GCM (`PROVIDER_CREDENTIALS_KEY`).
>
> Every rented machine has a record in `worker_leases`, from its creation until its provider has confirmed its deletion. A restarted gateway reads these records first. It goes on with the workers that it can still reach or that connect again within a minute, and deletes all other machines. It rents no machine before the Control Plane has returned the records: a request that needs one makes the gateway ask again at once, and fails if there is still no answer.
>
> If the Control Plane can't decrypt the credentials of a machine's provider, for example after a change of `PROVIDER_CREDENTIALS_KEY`, the gateway can't delete that machine. It logs an error with the machine's ID and tries again every minute. Set the old key again until the machine is gone. Or delete the machine at the provider yourself, and then its record with [`DELETE /internal/leases/:workerId`](./api-reference.md#internal-control-plane-endpoints-x-internal-secret).

Inspect `bun run ngpu fleet` and `bun run ngpu usage --model qwen-fast-unload` (add `--provider` or `--engine` to slice by backend) during a traffic burst: the gateway wakes `mac-studio-01` first at `$0/hr`, bursts additional replicas onto `runpod-burst` only while concurrent requests exceed `2`, and reaps every cloud pod back to zero once idle.

If you have two or more Macs cabled directly via Thunderbolt, you can also pool their unified memory into one logical scale-to-zero worker (`gang://<node0>,<node1>?transport=auto`) for models that do not fit on a single machine. Splitting the model takes [`mlx-lm` on every Mac](./local-development.md#install-mlx-lm-on-every-mac). With `transport=auto`, the gateway negotiates zero-copy RDMA (`jaccl`) when every member joins with `--rdma-device` on macOS 26.2+ Thunderbolt 5 hardware, falls back to TCP `ring` over Thunderbolt 3/4 IP Bridge (`--peer-addr 169.254.10.x`), fences all ranks atomically on idle or disconnect, and spills over to `--fallback-providers` whenever any member Mac is offline:

```bash
bun run ngpu providers add \
  --id office-tb-gang \
  --name "Office Thunderbolt Mac Gang" \
  --kind remote-node \
  --endpoint-url "gang://mac-studio-01,mac-studio-02?transport=auto"

# Join Rank 0 and Rank 1 on their respective Macs (add --rdma-device rdma_en2 on TB5 RDMA)
bun run ngpu node join --node-id mac-studio-01 --vram-mb 65536 --peer-addr 169.254.10.1
bun run ngpu node join --node-id mac-studio-02 --vram-mb 65536 --peer-addr 169.254.10.2
```

When you want explicit control over which GPU backend handles a session—for example, running `OpenCode` against your standby Mac while pinning `Pi` or a benchmark rollout to `runpod-burst` concurrently—target the provider directly via `<modelId>@<providerId>` or issue a provider-pinned key:

```bash
# Switch backends on demand from any harness or interactive /model picker
opencode run -m neargpu/qwen-fast-unload@office-mac-pool "Review crates/gateway/src/proxy.rs"
opencode run -m neargpu/qwen-fast-unload@runpod-burst "Review crates/gateway/src/coordinator.rs"

# Or pin a dedicated harness key to a specific GPU backend
bun run ngpu keys create \
  --name pi-cloud-key \
  --models qwen-fast-unload \
  --provider runpod-burst
```

### Step 4: Accelerate decode speed and gate custom quantizations (ML systems engineer)

When serving 30B+ coding models or adapting weights to an internal codebase, you can speed up multi-line code edits using zero-draft N-gram speculative decoding (`--spec-type ngram-mod`) or S3-synced draft models (`draft-dflash2` / `draft-eagle3` with `--spec-draft-sampling probabilistic`), opt into Apple Silicon `--engine splash` for SSD-persisted prefix checkpoints across scale-to-zero cycles, mount S3-backed LoRA `.gguf` adapters (`ngpu adapters push`), or run importance-matrix quantization (`ngpu adapt quantize`).

```bash
# Register a speculative-decoding model variant (zero extra draft VRAM)
bun run ngpu models push \
  --id qwen-coder-ngram \
  --s3-uri s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf \
  --vram-mb 4096 \
  --skip-seed \
  --spec-type ngram-mod \
  --spec-ngram-min 16 \
  --spec-ngram-max 48 \
  --spec-ngram-match 12

# Run a domain-calibrated imatrix quantization job into S3/R2
bun run ngpu adapt quantize \
  --id job-repo-q4km \
  --base-model qwen-coder \
  --dataset ./corpora/repo-samples.txt \
  --dataset-s3-uri s3://inference-weights/corpora/repo-samples.txt \
  --output-s3-uri s3://inference-weights/adapted/qwen-repo-q4km.gguf \
  --target-quant Q4_K_M \
  --chunks 16 \
  --s3-endpoint-url https://127.0.0.1:9297 \
  --register-model qwen-coder-candidate
```

Lower-bit quantizations and fine-tuned checkpoints reduce memory footprint and time-to-first-token (TTFT), yet they can silently degrade structured tool-call arguments or cause subtle compiler failures on real tasks. Deploying a faster checkpoint without measuring task resolution risks breaking every developer's coding agent.

Use `@neargpu/bench` (`bun run bench`) to evaluate both the baseline deployment and the candidate deployment on compiler-graded TypeScript and Rust tasks (or a `--suite swebench` slice), then run `ngpu adapt gate` with `--max-regression-pct 0`:

```bash
# 1. Capture baseline scorecard
bun run bench \
  --suite local-polyglot \
  --harness agent-loop \
  --model qwen-coder \
  --out-dir .data/bench/baseline

# 2. Capture candidate scorecard
bun run bench \
  --suite local-polyglot \
  --harness agent-loop \
  --model qwen-coder-ngram \
  --out-dir .data/bench/candidate

# 3. Enforce non-regression gate and record promotion outcome on the job ledger
bun run ngpu adapt gate \
  --job-id job-repo-q4km \
  --baseline .data/bench/baseline/scorecard.json \
  --candidate .data/bench/candidate/scorecard.json \
  --max-regression-pct 0
```

When the candidate preserves or improves `% Resolved`, `ngpu adapt gate` exits `0`, prints the accuracy and TTFT delta, and marks the job `promoted` in PostgreSQL:

```text
Promotion gate PASSED (promoted): 50.00% -> 50.00% (delta +0.00%, ttftDelta -215ms)
```

If `% Resolved` drops below the baseline, the command exits `1` and marks the job `rejected`, giving CI pipelines and operators an objective promotion check. To benchmark multi-turn KV-cache hit ratio, warm TTFT, and per-stream vs cluster-wide `tok/s` across `1`, `2`, and `4` concurrent streams (for example comparing `--engine llama-server` against `--engine splash` or `--engine mlx`), run `bun run bench --suite session-replay --streams 1,2,4 --model <model-id>` (see [`benchmarks.md`](./benchmarks.md#25-multi-stream-recorded-session-replay---suite-session-replay)).

## Next steps

You now know how to connect coding agents to `nearGPU`, operate an offline scale-to-zero stack, build local-first standby pools with cloud GPU failover, and gate speculative decoding or custom quantizations with objective benchmarks.

Next, explore the deep-dive reference guides for each subsystem:

- [Configure OpenCode, Pi, fx, and Anthropic Messages clients](./harnesses.md)
- [Set up offline local development and troubleshooting](./local-development.md)
- [Deploy to Vercel Fluid Compute, Cloudflare Workers/Containers, R2, and cloud GPUs](./cloud-deployment.md)
- [Run SWE-bench evaluations and scorecard regression gates](./benchmarks.md)
- [Review the HTTP API and environment variable reference](./api-reference.md)
