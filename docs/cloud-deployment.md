# Cloud Deployment Guide (Vercel, Cloudflare, AWS & Multi-Provider GPUs)

In production, the platform separates **lightweight stateless control**, **zero-egress model weight storage**, **long-lived SSE gateway routing**, and **ephemeral on-demand GPU workers** so you pay `$0` for GPU compute while idle.

---

## 1. Provision Serverless PostgreSQL (Neon)

Create a PostgreSQL database (for example on **Neon**) and note its connection string:

```text
postgresql://<user>:<password>@<endpoint>.neon.tech/<dbname>?sslmode=require
```

On first deployment, setting `AUTO_BOOTSTRAP_SCHEMA=1` on the Control Plane automatically runs the idempotent DDL bootstrap (`packages/db/src/migrate.ts`), or you can push the Drizzle schema directly from your workstation:

```bash
DATABASE_URL="postgresql://..." bunx --cwd packages/db drizzle-kit push
```

Generate three strong secrets (32+ random bytes each):

```bash
openssl rand -base64 32  # -> BETTER_AUTH_SECRET
openssl rand -base64 32  # -> PROVIDER_CREDENTIALS_KEY (encrypts cloud GPU API keys at rest)
openssl rand -base64 32  # -> INTERNAL_CONTROL_SECRET (shared between Control Plane & Gateway)
openssl rand -base64 32  # -> GATEWAY_CLUSTER_TOKEN (authenticates remote GPU workers)
```

---

## 2. Upload Model Weights to Zero-Egress S3 Storage (Cloudflare R2 or AWS S3)

Pulling a 20–140 GB model from standard cloud object storage into external GPU clouds (RunPod, Akash, OpenStack, Prime Intellect) can incur heavy per-GB egress charges on every cold start. **Cloudflare R2** exposes an S3-compatible API with **`$0` egress fees**.

1. Create an R2 bucket (e.g., `inference-weights`) and an R2 API token with Object Read & Write permissions.
2. Seed your `.gguf` (or `.safetensors`) model into R2 as concurrent 16 MiB shards + manifest using `neargpu-node-agent`:

```bash
AWS_ENDPOINT_URL="https://<cloudflare-account-id>.r2.cloudflarestorage.com" \
AWS_REGION="auto" \
AWS_ACCESS_KEY_ID="<r2-write-access-key-id>" \
AWS_SECRET_ACCESS_KEY="<r2-write-secret-access-key>" \
  ./target/debug/neargpu-node-agent seed-s3 \
  ./Qwen3-Coder-30B-A3B-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf
```

Create a **read-only** R2 token for GPU workers — you will attach those read-only credentials when registering your compute provider in Step 6.

---

## 3. Deploy the Control Plane (Pick One Hosting Adapter)

### Option A — Vercel Fluid Compute (`apps/control-plane/vercel.ts`)

`apps/control-plane/src/index.ts` exports a zero-config Hono app backed by Neon HTTP PostgreSQL.

1. Point a Vercel project's Root Directory to `apps/control-plane`.
2. Configure Environment Variables:
   - `DATABASE_URL` (`postgresql://...`)
   - `BETTER_AUTH_SECRET`
   - `BETTER_AUTH_URL` (`https://your-control-plane.vercel.app`)
   - `INTERNAL_CONTROL_SECRET`
   - `PROVIDER_CREDENTIALS_KEY`
   - `AUTO_BOOTSTRAP_SCHEMA=1` (can be removed after first request)
3. Deploy with `vercel deploy --prod`.

### Option B — Cloudflare Workers (`apps/control-plane/wrangler.jsonc`)

`apps/control-plane/src/worker.ts` isolates all secrets and Neon connections per request from Worker `env` bindings.

```bash
cd apps/control-plane
wrangler secret put DATABASE_URL
wrangler secret put BETTER_AUTH_SECRET
wrangler secret put INTERNAL_CONTROL_SECRET
wrangler secret put PROVIDER_CREDENTIALS_KEY
wrangler deploy
```

### Option C — AWS ECS Fargate / App Runner / Self-Hosted Container

Build and push the multi-stage Bun container from the repository root:

```bash
docker build -f infra/containers/control-plane.Dockerfile -t ghcr.io/<org>/neargpu-control-plane:latest .
```

Run with `DATABASE_URL`, `BETTER_AUTH_SECRET`, `BETTER_AUTH_URL`, `INTERNAL_CONTROL_SECRET`, and `PROVIDER_CREDENTIALS_KEY` (listens on `0.0.0.0:3001` with `SEED_LOCAL_DEFAULTS=0`).

---

## 4. Build & Push the CUDA GPU Worker Image

Build the worker image (`neargpu-node-agent` + pinned CUDA `llama-server` `ARG LLAMA_CPP_TAG=b13597`, zero inbound ports, `WORKER_USE_TUNNEL=1`) for `linux/amd64` GPU hosts and push it to a container registry reachable by your GPU providers:

```bash
docker buildx build --platform linux/amd64 \
  --build-arg LLAMA_CPP_TAG=b13597 \
  -f infra/containers/worker-cuda.Dockerfile \
  -t ghcr.io/<org>/neargpu-worker-cuda:latest \
  --push .
```

---

## 5. Deploy the Rust Scale-to-Zero Gateway

The Gateway terminates client `/v1/*` HTTP/SSE streams and `/internal/tunnel` reverse-WebSocket connections from standby Macs or zero-inbound-port GPU containers. Choose one of the three hosting options below (Cloudflare is optional, not required).

### Option A — Cloudflare Containers Durable Object (`infra/cloudflare-gateway/`)

Because standby workers hold stateful outbound WebSocket tunnels to the Gateway's in-memory `ScaleToZeroCoordinator`, `infra/cloudflare-gateway/wrangler.jsonc` configures `scheduling_policy = "durable_object"` (`max_instances = 1`) so every `/v1/*` request and `/internal/tunnel` WebSocket upgrade lands deterministically on the singleton `primary-gateway` container instance:

```bash
cd infra/cloudflare-gateway
wrangler secret put CONTROL_PLANE_URL
wrangler secret put INTERNAL_CONTROL_SECRET
wrangler secret put GATEWAY_CLUSTER_TOKEN
wrangler deploy
```

### Option B — Home Mac Gateway via `cloudflared` (Cloudflare Tunnel)

If you run `neargpu-gateway` on an always-on home Mac or Linux mini-PC and want HTTPS/WSS access from anywhere without opening router ports or paying for cloud containers, expose `:8080` through a free outbound Cloudflare Tunnel:

```bash
cloudflared tunnel run --url http://127.0.0.1:8080 <tunnel-name>
```

<!-- prettier-ignore -->
> [!TIP]
> The Gateway emits SSE `: keepalive` frames every `1.5s` during cold starts and WebSocket `Ping` frames every `20s` on `/internal/tunnel`, keeping connections active well below Cloudflare's ~100-second Proxy Read Timeout (`HTTP 524`).

### Option C — AWS ECS / App Runner / Self-Hosted Linux Container

Deploy `infra/containers/gateway.Dockerfile` directly on any container host or VM behind standard TLS (or access it privately over LAN / Tailscale without Cloudflare):

```bash
docker buildx build --platform linux/amd64 \
  -f infra/containers/gateway.Dockerfile \
  -t ghcr.io/<org>/neargpu-gateway:latest \
  --push .
```

Required Gateway environment variables across all options:

| Variable                     | Example Value                              | Purpose                                                                      |
| :--------------------------- | :----------------------------------------- | :--------------------------------------------------------------------------- |
| `CONTROL_PLANE_URL`          | `https://cp.example.com`                   | Base URL of your deployed Control Plane                                      |
| `INTERNAL_CONTROL_SECRET`    | `<matching secret>`                        | Authenticates Gateway → Control Plane internal calls & `worker_leases` sync  |
| `GATEWAY_PUBLIC_CONTROL_URL` | `https://gw.example.com`                   | Public HTTPS URL advertised to remote GPU workers for outbound registration  |
| `GATEWAY_CLUSTER_TOKEN`      | `<32-byte secret>`                         | Required in `x-cluster-token` header on `/internal/*` and `/internal/tunnel` |
| `WORKER_CONTAINER_IMAGE`     | `ghcr.io/<org>/neargpu-worker-cuda:latest` | Container image booted on cloud GPU providers                                |

---

## 6. Register Providers, Local-First Failover Topologies & Keys (`bun run ngpu`)

Use the `ngpu` operator CLI (`bun run ngpu`)—or the underlying REST endpoints documented in [`api-reference.md`](./api-reference.md)—to configure local-first standby Metal pooling with automatic cloud GPU burst and failover:

1. **Authenticate the CLI** (writes `~/.config/neargpu/config.json` with `0600` permissions; pass `--device` for browser device-code login):

   ```bash
   bun run ngpu login \
     --control-plane-url https://cp.example.com \
     --gateway-url https://gw.example.com \
     --cluster-token "<GATEWAY_CLUSTER_TOKEN>" \
     --email ops@example.com \
     --password "<strong-password>" \
     --sign-up
   ```

   Do this right after deploying: the first account closes sign-up behind it. If the answer is `Sign-up is closed` and you never signed up, someone else was first: start again with an empty database.

   Every account can change providers, models and deployments and use every model. To add a teammate, set `ALLOW_SIGN_UP=1` on the Control Plane, let them sign up, and remove it again.

   <!-- prettier-ignore -->
   > [!IMPORTANT]
   > Earlier versions let anyone sign up, and those accounts keep working. After updating, look at the accounts in the database:
   >
   > ```sql
   > SELECT id, email, created_at FROM "user" ORDER BY created_at;
   > ```
   >
   > Delete the ones you don't know, and those of old benchmark runs (`bench-…@local.inference`): their password can be worked out from the run ID in `scorecard.md`. Deleting a user deletes their sessions and API keys too, and keeps the usage history.

2. **Register Standby & Cloud GPU Providers** (`POST /api/v1/providers` encrypts `credentials` at rest with AES-256-GCM):

   ```bash
   # Optional: local/remote Apple Silicon standby pool ($0 compute cost when awake)
   bun run ngpu providers add \
     --id mac-pool \
     --name "Remote Apple Silicon Standby Pool" \
     --kind remote-node

   # Cloud burst/failover provider (RunPod REST v2 + zero-egress Cloudflare R2)
   bun run ngpu providers add \
     --id runpod-prod \
     --name "RunPod Secure Cloud" \
     --kind runpod \
     --endpoint-url https://api.runpod.io/v2 \
     --region global \
     --api-key "<RUNPOD_API_KEY>" \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_READONLY_KEY_ID>" \
     --s3-secret-access-key "<R2_READONLY_SECRET>"
   ```

   Other supported cloud `--kind` drivers:
   - **`akash`** (Akash Network decentralized GPU grid): `--endpoint-url https://console-api.akash.network --api-key "<AKASH_CONSOLE_API_KEY>"`
   - **`openstack`** (OpenStack Nova/Ironic clouds & bare-metal): `--endpoint-url https://<nova-endpoint>/v2.1 --api-key "<OS_AUTH_TOKEN>"`
   - **`prime-intellect`**: `--endpoint-url https://api.primeintellect.ai/api/v1 --api-key "<PRIME_API_KEY>"`
   - **`aws-ec2`** (`g6e.xlarge`, `g6e.12xlarge`, `p5.48xlarge`): `--region us-east-1 --aws-access-key-id "<ID>" --aws-secret-access-key "<SECRET>"` (with `AWS_GPU_WORKER_AMI` set on the Gateway)

3. **Push Weights to R2/S3 & Create an Autoscaling Failover Deployment:**

   ```bash
   bun run ngpu models push \
     --id qwen3-coder-30b \
     --name "Qwen3 Coder 30B A3B" \
     --hf-repo unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF \
     --file ./Qwen3-Coder-30B-A3B-Q4_K_M.gguf \
     --s3-uri s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_WRITE_KEY_ID>" \
     --s3-secret-access-key "<R2_WRITE_SECRET>" \
     --vram-mb 24576 \
     --context-length 65536

   bun run ngpu deployments create \
     --id dep-qwen3-coder-30b \
     --model qwen3-coder-30b \
     --provider mac-pool \
     --fallback-providers runpod-prod \
     --instance-type "NVIDIA RTX A6000" \
     --min-replicas 0 \
     --max-replicas 3 \
     --max-concurrent 4 \
     --idle-timeout 600
   ```

   - **Standby Mac onboarding:** Run `bun run ngpu node join --gateway-url https://gw.example.com --cluster-token "<GATEWAY_CLUSTER_TOKEN>" --vram-mb 65536` on any secondary Mac to join `mac-pool` outbound over `wss://gw.example.com/internal/tunnel`.
   - **Multi-Mac Thunderbolt gang pooling (`gang://`):** To pool unified memory across two or more Thunderbolt-cabled Macs for 70B+ `--engine mlx` or `mistral-rs` models, register `--kind remote-node --endpoint-url "gang://mac-0,mac-1?transport=auto"`, push the MLX checkpoint directory (`ngpu models push --engine mlx --file <mlx-dir> ...`), and join each Mac with `--peer-addr 169.254.10.<n>` (plus `--rdma-device rdma_en2` on macOS 26.2+ Thunderbolt 5 RDMA hosts; Thunderbolt 3/4 hosts negotiate TCP `ring` automatically). Each Mac shards the unpacked MLX directory via the built-in `mlx_lm` driver (`MLX_PYTHON_BIN` / `python3`) or a custom [`MLX_DISTRIBUTED_BIN` runner](./local-development.md#supply-the-mlx-runner); if neither sharding runtime is available and `--vram-mb` exceeds Rank `0`'s single-Mac capacity, Rank `0`'s OOM guard fails over cleanly to `runpod-prod`. Collective traffic stays strictly on the local Thunderbolt cable while `/v1/*` streams traverse Rank `0`'s outbound `wss://` tunnel. If any member Mac sleeps or disconnects, the Gateway immediately fences surviving siblings back to `0 MB` and fails over to `runpod-prod`.
   - **Local-first burst & crash-safe leases:** Requests wake connected standby Macs or Thunderbolt gangs first; when local nodes are offline or all active workers reach `--max-concurrent`, the Gateway bursts onto `runpod-prod` up to `--max-replicas` and records cloud `worker_leases` in PostgreSQL so Gateway restarts never leak billed cloud GPUs.

4. **Issue a Scoped `ngpu_sk_...` API Key for Your Harnesses:**

   ```bash
   bun run ngpu keys create --name laptop-opencode --models qwen3-coder-30b
   ```

   Point `OpenCode`, `Pi`, or `fx` at `https://gw.example.com/v1` with that `ngpu_sk_...` key (see [`harnesses.md`](./harnesses.md)).

---

## 7. Speculative Decoding, LoRA Adapters & Benchmark-Gated Adaptation

Once baseline telemetry and `@neargpu/bench` scorecards are established, accelerate generation speed and adapt models to your codebase without sacrificing accuracy:

1. **Zero-Draft (`ngram-mod`) or Draft-Model (`draft-simple` / `draft-eagle3` / `draft-dflash2`) Speculative Decoding:**

   ```bash
   # Zero extra VRAM: N-gram speculative decoding works well on repetitive code edits & diffs
   bun run ngpu models push \
     --id qwen3-coder-30b-spec \
     --s3-uri s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf \
     --skip-seed \
     --vram-mb 24576 \
     --spec-type ngram-mod \
     --spec-ngram-min 16 \
     --spec-ngram-max 48 \
     --spec-ngram-match 12
   ```

   _(For draft-model decoding, upload a smaller compatible draft `.gguf` and pass `--spec-type draft-dflash2 --spec-draft-file ./dflash2.gguf --spec-draft-s3-uri s3://inference-weights/dflash2.gguf --spec-draft-max 7 --spec-draft-sampling probabilistic`, or use `draft-simple` / `draft-eagle3`.)_

2. **S3/R2-Backed LoRA Adapter Mounting (`--lora-scaled`):**

   ```bash
   bun run ngpu adapters push \
     --id org-repo-lora \
     --base-model qwen3-coder-30b-spec \
     --file ./org-repo-lora.gguf \
     --s3-uri s3://inference-weights/adapters/org-repo-lora.gguf \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto

   bun run ngpu deployments create \
     --id dep-qwen3-spec-lora \
     --model qwen3-coder-30b-spec \
     --provider mac-pool \
     --fallback-providers runpod-prod \
     --adapters org-repo-lora:0.85
   ```

3. **Domain-Calibrated `imatrix` Quantization & Fine-Tuning Gated on `@neargpu/bench`:**
   `infra/containers/worker-cuda.Dockerfile` bundles `llama-imatrix`, `llama-quantize`, and `llama-finetune` alongside `neargpu-node-agent` so you can run calibration or fine-tuning jobs on either a local Metal Mac or an ephemeral CUDA container (using `BF16`/`F16` base weights for production `imatrix` runs) and gate promotion via `bun run ngpu adapt gate` (see [`benchmarks.md`](./benchmarks.md)).
