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

Build the worker image (`neargpu-node-agent` + CUDA `llama-server`, zero inbound ports) for `linux/amd64` GPU hosts and push it to a container registry reachable by your GPU providers:

```bash
docker buildx build --platform linux/amd64 \
  -f infra/containers/worker-cuda.Dockerfile \
  -t ghcr.io/<org>/neargpu-worker-cuda:latest \
  --push .
```

---

## 5. Deploy the Rust Scale-to-Zero Gateway

Deploy `infra/containers/gateway.Dockerfile` on any container host that supports long-lived streaming HTTP responses without small request/response body caps (e.g., AWS ECS/App Runner, Cloudflare Containers, or a lightweight Linux VM behind TLS):

```bash
docker buildx build --platform linux/amd64 \
  -f infra/containers/gateway.Dockerfile \
  -t ghcr.io/<org>/neargpu-gateway:latest \
  --push .
```

Required Gateway environment variables:

| Variable | Example Value | Purpose |
| :--- | :--- | :--- |
| `CONTROL_PLANE_URL` | `https://cp.example.com` | Base URL of your deployed Control Plane |
| `INTERNAL_CONTROL_SECRET` | `<matching secret>` | Authenticates Gateway → Control Plane internal calls |
| `GATEWAY_PUBLIC_CONTROL_URL` | `https://gw.example.com` | Public HTTPS URL advertised to remote GPU workers for outbound registration |
| `GATEWAY_CLUSTER_TOKEN` | `<32-byte secret>` | Required in `x-cluster-token` header on `/internal/*` worker routes |
| `WORKER_CONTAINER_IMAGE` | `ghcr.io/<org>/neargpu-worker-cuda:latest` | Container image booted on GPU providers |

---

## 6. Register Cloud GPU Providers, Models & Deployments

1. **Create your operator account** and grab your session Bearer token (`set-auth-token` header or JSON `token`):
   ```bash
   curl -i https://cp.example.com/api/auth/sign-up/email \
     -H "Content-Type: application/json" \
     -d '{"name":"Operator","email":"ops@example.com","password":"<strong-password>"}'
   ```

2. **Register a GPU Provider** (`POST /api/v1/providers` encrypts `credentials` at rest with AES-256-GCM):

   - **RunPod + Cloudflare R2:**
     ```bash
     curl -X POST https://cp.example.com/api/v1/providers \
       -H "Authorization: Bearer <SESSION_TOKEN>" \
       -H "Content-Type: application/json" \
       -d '{
         "id": "runpod-prod",
         "name": "RunPod Secure Cloud",
         "kind": "runpod",
         "endpointUrl": "https://rest.runpod.io/v1",
         "region": "global",
         "credentials": {
           "apiKey": "<RUNPOD_API_KEY>",
           "s3EndpointUrl": "https://<acct>.r2.cloudflarestorage.com",
           "s3Region": "auto",
           "s3AccessKeyId": "<R2_READONLY_KEY_ID>",
           "s3SecretAccessKey": "<R2_READONLY_SECRET>"
         }
       }'
     ```

   - **Akash Network (Open-Source Decentralized GPU Grid):**
     Set `"kind": "akash"`, `"endpointUrl": "https://console-api.akash.network"`, and `"credentials": { "apiKey": "<AKASH_CONSOLE_API_KEY>", ... }`.

   - **OpenStack Nova/Ironic (OVHcloud, Infomaniak, Chameleon, Bare-Metal):**
     Set `"kind": "openstack"`, `"endpointUrl": "https://<nova-endpoint>/v2.1"`, and `"credentials": { "apiKey": "<OS_AUTH_TOKEN>", ... }`.

   - **Prime Intellect:**
     Set `"kind": "prime-intellect"`, `"endpointUrl": "https://api.primeintellect.ai/api/v1"`, and `"credentials": { "apiKey": "<PRIME_API_KEY>", ... }`.

   - **AWS EC2 GPU Instances (`g6e.xlarge`, `g6e.12xlarge`, `p5.48xlarge`):**
     Set `"kind": "aws-ec2"`, `"region": "us-east-1"`, omit `endpointUrl` (uses real AWS EC2), and pass `"awsAccessKeyId"` / `"awsSecretAccessKey"` in `"credentials"`. Ensure `AWS_GPU_WORKER_AMI` on the Gateway points to an Ubuntu/AL2023 NVIDIA Docker AMI in that region.

3. **Register the Model & Scale-to-Zero Deployment:**
   ```bash
   curl -X POST https://cp.example.com/api/v1/models \
     -H "Authorization: Bearer <SESSION_TOKEN>" \
     -H "Content-Type: application/json" \
     -d '{
       "id": "qwen3-coder-30b",
       "displayName": "Qwen3 Coder 30B A3B",
       "hfRepo": "unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF",
       "s3Uri": "s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf",
       "format": "gguf",
       "engine": "llama-server",
       "vramRequiredMb": 24576,
       "engineConfig": {
         "contextLength": 65536,
         "toolCallGrammar": true,
         "cacheReuseTokens": 256
       }
     }'

   curl -X POST https://cp.example.com/api/v1/deployments \
     -H "Authorization: Bearer <SESSION_TOKEN>" \
     -H "Content-Type: application/json" \
     -d '{
       "id": "dep-qwen3-coder-30b",
       "modelId": "qwen3-coder-30b",
       "providerId": "runpod-prod",
       "instanceType": "NVIDIA RTX A6000",
       "minReplicas": 0,
       "maxReplicas": 2,
       "idleTimeoutSec": 600
     }'
   ```

4. **Issue a Scoped `ngpu_sk_...` API Key for Your Harnesses:**
   ```bash
   curl -X POST https://cp.example.com/api/v1/keys \
     -H "Authorization: Bearer <SESSION_TOKEN>" \
     -H "Content-Type: application/json" \
     -d '{"name": "laptop-opencode", "allowedModels": ["qwen3-coder-30b"]}'
   ```
   Point `OpenCode`, `Pi`, or `fx` at `https://gw.example.com/v1` with that `ngpu_sk_...` key (see [`docs/harnesses.md`](./harnesses.md)).
