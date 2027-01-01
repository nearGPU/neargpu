# Cloud Deployment Guide (Vercel, Cloudflare, AWS & Multi-Provider GPUs)

In production, the platform separates **lightweight stateless control**, **zero-egress model weight storage**, **long-lived SSE gateway routing**, and **ephemeral on-demand GPU workers** so you pay `$0` for GPU compute while idle.

To try a rented GPU from your Mac first, without deploying anything, follow [Your First Rented GPU](./first-rented-gpu.md). This guide covers the setup on servers, every provider and every setting.

---

## 1. Provision Serverless PostgreSQL (Neon)

Create a PostgreSQL database (for example on **Neon**) and note its connection string:

```text
postgresql://<user>:<password>@<endpoint>.neon.tech/<dbname>?sslmode=require
```

On the first deployment and after every update, setting `AUTO_BOOTSTRAP_SCHEMA=1` on the Control Plane automatically runs the idempotent DDL bootstrap (`packages/db/src/migrate.ts`), or you can push the Drizzle schema directly from your workstation. The container does this by itself at every start.

```bash
DATABASE_URL="postgresql://..." bunx --cwd packages/db drizzle-kit push
```

Generate four strong secrets (32+ random bytes each):

```bash
openssl rand -base64 32  # -> BETTER_AUTH_SECRET
openssl rand -base64 32  # -> PROVIDER_CREDENTIALS_KEY (encrypts cloud GPU API keys at rest)
openssl rand -base64 32  # -> INTERNAL_CONTROL_SECRET (shared between Control Plane & Gateway)
openssl rand -base64 32  # -> GATEWAY_CLUSTER_TOKEN (authenticates remote GPU workers)
```

The Control Plane doesn't work without `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET`: the container stops at its start, and on Vercel and Cloudflare Workers every request gets an error. Both name what is missing. A blank value or one from the source code counts as missing. Without `PROVIDER_CREDENTIALS_KEY`, `BETTER_AUTH_SECRET` encrypts the credentials.

The Gateway doesn't start without `GATEWAY_CLUSTER_TOKEN`, and says so. On Cloudflare, every request gets the error instead.

<!-- prettier-ignore -->
> [!IMPORTANT]
> Earlier versions used values from the source code in place of missing secrets. If your Control Plane ran without an `INTERNAL_CONTROL_SECRET` of its own, anyone who could reach it could read the credentials of your providers. Set the secret on the Control Plane and the Gateway, and replace those credentials: revoke them at the cloud provider, register each provider with new ones under a new ID (`ngpu providers add`), and create its deployments with that ID.
>
> Register the providers again as well after you change `PROVIDER_CREDENTIALS_KEY`, or `BETTER_AUTH_SECRET` where that one encrypts the credentials: the Control Plane can't read what it stored under the old value. A new `BETTER_AUTH_SECRET` also signs everyone out. API keys keep working.

---

## 2. Upload Model Weights to Zero-Egress S3 Storage (Cloudflare R2 or AWS S3)

Pulling a 20–140 GB model from standard cloud object storage into external GPU clouds (RunPod, Akash, OpenStack, Prime Intellect) can incur heavy per-GB egress charges on every cold start. **Cloudflare R2** exposes an S3-compatible API with **`$0` egress fees**.

1. Create an R2 bucket (e.g., `inference-weights`) and an R2 API token with Object Read & Write permissions. Limit the token to this bucket, because Cloudflare's form starts with all buckets of the account.
2. Seed your `.gguf` / `.safetensors` file — or an entire multi-file MLX / `.safetensors` checkpoint directory (packed automatically into concurrent 16 MiB tar shards + `.manifest.json`) — into R2 using `neargpu-node-agent seed-s3` (or directly via `ngpu models push --file <file_or_dir>` in Step 6):

```bash
AWS_ENDPOINT_URL="https://<cloudflare-account-id>.r2.cloudflarestorage.com" \
AWS_REGION="auto" \
AWS_ACCESS_KEY_ID="<r2-write-access-key-id>" \
AWS_SECRET_ACCESS_KEY="<r2-write-secret-access-key>" \
  ./target/debug/neargpu-node-agent seed-s3 \
  ./Qwen3-Coder-30B-A3B-Q4_K_M.gguf \
  s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf
```

Create a **read-only** R2 token for GPU workers, limited to the same bucket — you will attach those read-only credentials when registering your compute provider in Step 6. Of the values that Cloudflare shows for a token, nearGPU needs the Access Key ID and the Secret Access Key.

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
   - `AUTO_BOOTSTRAP_SCHEMA=1` (can be removed after the first request, and is needed again for the first one after an update)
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

<!-- prettier-ignore -->
> [!NOTE]
> Across all three hosting adapters, public sign-up closes automatically as soon as the first operator account is created (`403 SIGN_UP_CLOSED`). On Cloudflare Workers (`src/worker.ts`), `ALLOW_SIGN_UP` is read strictly from per-request Worker `env` bindings (`wrangler secret put ALLOW_SIGN_UP` or `[vars]` in `wrangler.jsonc`), never from global `process.env`.

---

## 4. The Worker Image for Rented GPUs

A rented machine runs the worker from a container image. You don't have to build or name one: the Gateway asks the provider for `ghcr.io/neargpu/worker-cuda:<version>`, with its own version. Every version since 0.3.0 has this image. It is for `linux/amd64` and NVIDIA GPUs, opens no port, and needs a host that offers CUDA 12.8 or later.

Anyone can load it without a login, and check which commit and workflow it was built from:

```bash
gh attestation verify oci://ghcr.io/neargpu/worker-cuda:X.Y.Z --repo nearGPU/neargpu
```

The image contains NVIDIA's CUDA software. Whoever uses the image or passes it on accepts the [NVIDIA Deep Learning Container License](https://developer.nvidia.com/ngc/nvidia-deep-learning-container-license) for that part. nearGPU's own part is under the Apache License 2.0, `llama.cpp` is under the MIT License, and Ubuntu's packages have their own licenses.

**Give the first start more time.** The provider first loads the image, a download of 2.7 GB. Then the worker loads the model, and only after that does it join the Gateway. A machine whose worker hasn't joined after 180 seconds is deleted, and a request that waits for it fails after 300. Raise both limits on the Gateway for a large model or a slow host, for example:

```bash
WORKER_JOIN_TIMEOUT_SEC=900
COLD_START_TIMEOUT_SEC=900
```

The Gateway doesn't wait that long for a machine that has ended. It asks the provider about a new machine every 10 seconds, and fails the waiting requests within half a minute after the machine's end. The next request then starts a new one. On RunPod and EC2, a machine ends soon after its worker has failed for good. On Akash, OpenStack and Prime Intellect, it runs on without its worker, so the limit decides there. Either way, `ngpu fleet` shows [why the worker has failed](#why-a-start-has-failed) as soon as it has said so.

### Use an image of your own

You need one if you have changed the worker, if you want another `llama.cpp`, or if your Gateway is older than 0.3.0. Build it for `linux/amd64` and push it to a container registry. It has to be public, because the Gateway can't pass a registry login to the providers:

```bash
docker buildx build --platform linux/amd64 \
  -f infra/containers/worker-cuda.Dockerfile \
  -t ghcr.io/<org>/neargpu-worker-cuda:latest \
  --push .
```

The Dockerfile names its base images by digest, so the same commit always gives you the same `llama.cpp` and CUDA versions. To build on another `llama.cpp`, add its two images in full. `docker buildx imagetools inspect <image>` shows the digest:

```bash
  --build-arg LLAMA_SERVER_IMAGE=ghcr.io/ggml-org/llama.cpp:server-cuda-<build>@sha256:<digest> \
  --build-arg LLAMA_TOOLS_IMAGE=ghcr.io/ggml-org/llama.cpp:full-cuda-<build>@sha256:<digest> \
```

They replace the argument `LLAMA_CPP_TAG`, which no longer has an effect.

Then name it on the Gateway:

```bash
WORKER_CONTAINER_IMAGE=ghcr.io/<org>/neargpu-worker-cuda:latest
```

Build and push it again whenever you update the Gateway. An older worker still runs, but without what has been fixed since. One from 0.3.0, for example, doesn't say why its start has failed. One from 0.1.0 also doesn't come back after a broken connection, and doesn't report an engine that has crashed.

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

| Variable                     | Example Value            | Purpose                                                                      |
| :--------------------------- | :----------------------- | :--------------------------------------------------------------------------- |
| `CONTROL_PLANE_URL`          | `https://cp.example.com` | Base URL of your deployed Control Plane                                      |
| `INTERNAL_CONTROL_SECRET`    | `<matching secret>`      | Authenticates Gateway → Control Plane internal calls & `worker_leases` sync  |
| `GATEWAY_PUBLIC_CONTROL_URL` | `https://gw.example.com` | Public HTTPS URL advertised to remote GPU workers for outbound registration  |
| `GATEWAY_CLUSTER_TOKEN`      | `<32-byte secret>`       | Required in `x-cluster-token` header on `/internal/*` and `/internal/tunnel` |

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

2. **Register Standby & Cloud GPU Providers** (`POST /api/v1/providers` encrypts `credentials` at rest with AES-256-GCM using `PROVIDER_CREDENTIALS_KEY`).

   Every cloud provider driver (`crates/provisioner`) boots workers with `WORKER_USE_TUNNEL=1` and `WORKER_BOOTSTRAP_JSON`, so **cloud GPU instances need zero inbound firewall ports** — workers dial outbound over HTTPS/WSS (`x-cluster-token`) to `GATEWAY_PUBLIC_CONTROL_URL`, pull sharded weights directly from your read-only R2/S3 credentials, and record their authoritative `provider_instance_id` in PostgreSQL `worker_leases` so Gateway restarts re-adopt active workers or terminate orphans without leaked GPU billing.

   If a cloud worker loses its connection, the Gateway keeps its machine for 60 seconds, because a new one would first have to load the model again. Requests wait for the worker in the meantime. If it doesn't come back, the Gateway deletes the machine and starts a new one for them. The same holds for the workers that were connected when the Gateway was restarted. A connection through which nothing has come for 60 seconds, not even the answer to a ping, counts as lost too. [`WORKER_RECONNECT_TIMEOUT_SEC`](./api-reference.md#gateway--provisioner-cratesgateway-cratesprovisioner) changes the time that a worker has to come back, and `0` switches this off.

   The worker keeps the model loaded and tries to connect again, at first after a second and later every 15 seconds. It ends by itself when the Gateway refuses it, when its engine has crashed, and when it has had no connection for as long as the deployment's `--idle-timeout`.

   On RunPod and EC2, a machine ends together with its worker. So if the Gateway stays off, nothing is left running there once the idle timeout has passed, unless your own EC2 image starts the worker without `WORKER_USE_TUNNEL=1`. On Akash, OpenStack and Prime Intellect, only the Gateway deletes machines. If it stays off while machines run there, delete them at the provider yourself.

   The Gateway sends the provider's key to `--endpoint-url`, and with each order also the storage keys. So it follows a redirect only while scheme, host and port stay the same. Any other redirect fails the call, and nothing is sent to the new address. `ngpu fleet` and the Gateway's log name the server that the address leads to. If that is the right one, register the provider again under a new ID with its address, and create its deployments with that ID. Don't change from `https://` to `http://`, because the keys would then travel unencrypted.

   #### Provider A — Remote Apple Silicon Standby Pools & Thunderbolt Gangs (`--kind remote-node`)

   Pools existing Apple Silicon Macs over outbound WebSocket (`/internal/tunnel`) at `$0/hr` marginal compute cost:

   - **Shared pool (`--endpoint-url` omitted):** Claims any idle connected standby node with sufficient `--vram-mb` (preferring a node whose `--node-id` matches `--id`).
   - **Pinned machine (`--endpoint-url node://<nodeId>`):** Routes strictly to one named standby Mac so you can target specific machines via `<model>@<provider>`.
   - **Thunderbolt multi-Mac gang (`--endpoint-url "gang://<node0>,<node1>[,...]?transport=auto"`):** Pools unified memory across two or more Thunderbolt-cabled Macs (`jaccl` zero-copy RDMA on macOS 26.2+ Thunderbolt 5 with `--rdma-device`, or TCP `ring` over Thunderbolt 3/4 IP Bridge `--peer-addr 169.254.10.x`).

   ```bash
   # Single-Mac or multi-Mac standby pool
   bun run ngpu providers add \
     --id mac-pool \
     --name "Remote Apple Silicon Standby Pool" \
     --kind remote-node

   # On each standby Mac (install via `cargo install neargpu-node-agent` or run from checkout):
   ngpu node join \
     --gateway-url https://gw.example.com \
     --cluster-token "<GATEWAY_CLUSTER_TOKEN>" \
     --node-id mac-studio-01 \
     --vram-mb 53000
   ```

   #### Provider B — RunPod Secure & Community Cloud (`--kind runpod`)

   Uses the RunPod Pod REST v2 API (`https://api.runpod.io/v2`, `POST /pods` / `GET /pods/{id}` / `DELETE /pods/{id}`):

   - **Authentication:** Pass `--api-key "<RUNPOD_API_KEY>"` (encrypted in PostgreSQL) or set `RUNPOD_API_KEY` on the Gateway as a fallback. In RunPod's form for a new key, allow Read and Write for Pods. The Gateway needs nothing else.
   - **GPU sizing (`--instance-type` on `ngpu deployments create`):** Maps directly to RunPod's `gpu.id` string — for example `"NVIDIA L40S"`, `"NVIDIA RTX A6000"`, `"NVIDIA GeForce RTX 4090"`, or `"NVIDIA H100 80GB HBM3"`.
   - **CUDA version of the host:** The Gateway asks only for hosts that offer CUDA 12.8 or later, because the worker image needs it. If your own image needs another version, set `RUNPOD_MIN_CUDA_VERSION` on the Gateway, for example to `13.0`. Set it to a blank value if the image doesn't use CUDA.
   - **Container & disk:** Boots `WORKER_CONTAINER_IMAGE` with `gpu.count = 1`, automatically sizes container disk to `max(40 GB, ceil(vramRequiredMb / 1024 * 2))`, and exposes zero inbound ports.
   - **End of a pod:** RunPod deletes the pod by itself once the worker has ended. If the worker failed, RunPod first restarts it up to three times.

   ```bash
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

   #### Provider C — AWS EC2 GPU Instances (`--kind aws-ec2`)

   Uses `aws-sdk-ec2` (`ec2:RunInstances`, `ec2:DescribeInstances`, `ec2:TerminateInstances`) with a dual-mode `#!/usr/bin/env bash` `cloud-init` `UserData` script:

   - **Login and IAM permissions:** The Gateway logs in to EC2 with the provider's `--aws-access-key-id` / `--aws-secret-access-key`. Without them it uses the AWS credentials of its own environment, such as the task role on ECS. This IAM user or role requires `ec2:RunInstances`, `ec2:DescribeInstances`, `ec2:TerminateInstances`, and `ec2:CreateTags`. Instances are tagged automatically with `inference:managed=true`, `inference:deployment-id`, and `inference:model-id`.
   - **Storage keys are only for storage:** `--s3-access-key-id` / `--s3-secret-access-key` never sign a call to EC2, so an AWS role works next to R2 keys. Earlier versions used the storage keys for EC2 as well when a provider had no AWS keys. If yours relied on that, register it again under a new ID, with the same keys as AWS keys too, and create its deployments with that ID.
   - **Gateway AMI setting (`AWS_GPU_WORKER_AMI`):** Set `AWS_GPU_WORKER_AMI=<ami-id>` on the Gateway for your target `--region`. On boot, `cloud-init` runs `neargpu-node-agent` directly if preinstalled on `PATH` (set `WORKER_USE_TUNNEL=1` in `/etc/environment` when the Gateway is outside the VPC), or falls back automatically to `docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON "<WORKER_CONTAINER_IMAGE>"` (works out of the box on AWS Deep Learning Base GPU Ubuntu AMIs with Docker + NVIDIA Container Toolkit).
   - **End of an instance:** The boot script shuts the instance down once the worker has ended or could not be started, and AWS then terminates it. This needs no call from the Gateway. But a worker that your AMI starts without `WORKER_USE_TUNNEL=1` does not notice when the Gateway is gone. Its instance runs on until the Gateway is back or you terminate it yourself.
   - **VPC & Security Group:** `AwsEc2Provider` launches into the region's default VPC. With `WORKER_USE_TUNNEL=1`, the default security group requires **zero inbound rules** — only outbound HTTPS (`443`) to your Gateway, container registry, and R2/S3 bucket.
   - **GPU sizing (`--instance-type`):** Standard EC2 GPU instance types such as `g6.xlarge` (L4 24 GB), `g6e.xlarge` / `g6e.2xlarge` (L40S 48 GB), `g5.2xlarge` (A10G 24 GB), or `p5.48xlarge` (8x H100).

   ```bash
   bun run ngpu providers add \
     --id aws-us-east \
     --name "AWS EC2 L40S Burst" \
     --kind aws-ec2 \
     --region us-east-1 \
     --aws-access-key-id "<AWS_ACCESS_KEY_ID>" \
     --aws-secret-access-key "<AWS_SECRET_ACCESS_KEY>" \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_READONLY_KEY_ID>" \
     --s3-secret-access-key "<R2_READONLY_SECRET>"
   ```

   #### Provider D — Akash Network Decentralized GPU Grid (`--kind akash`)

   Uses the Akash Console Managed Wallet REST API (`https://console-api.akash.network`, `/v1/deployments`) to lease decentralized NVIDIA GPUs on demand without managing Cosmos wallets on the Gateway:

   - **Authentication:** Pass `--api-key "<AKASH_CONSOLE_API_KEY>"` (`x-api-key`, or `AKASH_CONSOLE_API_KEY` env fallback on the Gateway).
   - **Generated SDL v2.0 profile:** Requests `1` NVIDIA GPU with `ram >= max(8 GiB, ceil(vramRequiredMb / 1024))`, `8` vCPU, `2x` system RAM, and `64Gi` ephemeral storage, booting `WORKER_CONTAINER_IMAGE` with `WORKER_USE_TUNNEL=1` and **no `expose:` stanza** (zero public ports opened on decentralized hosts). On idle timeout, `DELETE /v1/deployments/{dseq}` closes the lease immediately.

   ```bash
   bun run ngpu providers add \
     --id akash-grid \
     --name "Akash Decentralized GPU Grid" \
     --kind akash \
     --endpoint-url https://console-api.akash.network \
     --region global \
     --api-key "<AKASH_CONSOLE_API_KEY>" \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_READONLY_KEY_ID>" \
     --s3-secret-access-key "<R2_READONLY_SECRET>"
   ```

   #### Provider E — OpenStack Nova / Ironic Sovereign & Bare-Metal Clouds (`--kind openstack`)

   Targets any OpenStack Compute API v2.1 endpoint (OVHcloud Public Cloud, Infomaniak, Chameleon Cloud, Genesis Cloud, or private Nova/Ironic bare-metal clusters):

   - **Endpoint & authentication:** Pass your Keystone catalog's Nova v2.1 URL in `--endpoint-url` (for example `https://compute.gra9.cloud.ovh.net/v2.1/<tenant-id>`) and `--api-key "<OS_AUTH_TOKEN>"` (`X-Auth-Token`, or `OS_AUTH_TOKEN` env fallback).
   - **Glance image (`OS_GPU_IMAGE_ID`) & `--instance-type`:** `--instance-type` maps to Nova `flavorRef`. Set `OS_GPU_IMAGE_ID=<glance-image-uuid-or-name>` on the Gateway (default `ubuntu-24.04-cuda-node-agent`). `OpenStackProvider` injects base64-encoded JSON `WorkerBootstrapPayload` as Nova `user_data`; configure a boot script or `cloud-init` unit in your Glance image to read `/var/lib/cloud/instance/user-data.txt` (or `http://169.254.169.254/openstack/latest/user_data`) into `WORKER_BOOTSTRAP_JSON` with `WORKER_USE_TUNNEL=1` and launch `neargpu-node-agent` (or `docker run --rm --gpus all -e WORKER_USE_TUNNEL=1 -e WORKER_BOOTSTRAP_JSON <image>`).

   ```bash
   bun run ngpu providers add \
     --id openstack-eu \
     --name "OpenStack Sovereign GPU Pool" \
     --kind openstack \
     --endpoint-url "https://compute.region.example.org/v2.1/<project-id>" \
     --region GRA9 \
     --api-key "<OS_AUTH_TOKEN>" \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_READONLY_KEY_ID>" \
     --s3-secret-access-key "<R2_READONLY_SECRET>"
   ```

   #### Provider F — Prime Intellect Multi-Cloud GPU Aggregator (`--kind prime-intellect`)

   Uses the Prime Intellect Pods REST API (`https://api.primeintellect.ai/api/v1`, `POST /pods/` / `GET /pods/{id}` / `DELETE /pods/{id}`):

   - **Authentication & GPU type:** Pass `--api-key "<PRIME_INTELLECT_API_KEY>"` (Bearer token, or `PRIME_INTELLECT_API_KEY` env fallback). `--instance-type` maps to `pod.gpuType` (`gpuCount: 1`, for example `"L40S_48GB"`, `"A100_80GB"`, `"H100_80GB"`, or `"RTX4090_24GB"`), running `WORKER_CONTAINER_IMAGE` with `WORKER_USE_TUNNEL=1`.

   ```bash
   bun run ngpu providers add \
     --id prime-burst \
     --name "Prime Intellect Aggregated GPUs" \
     --kind prime-intellect \
     --endpoint-url https://api.primeintellect.ai/api/v1 \
     --region global \
     --api-key "<PRIME_INTELLECT_API_KEY>" \
     --s3-endpoint-url "https://<acct>.r2.cloudflarestorage.com" \
     --s3-region auto \
     --s3-access-key-id "<R2_READONLY_KEY_ID>" \
     --s3-secret-access-key "<R2_READONLY_SECRET>"
   ```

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
     --fallback-instance-types "NVIDIA L40S,NVIDIA RTX 6000 Ada Generation" \
     --min-replicas 0 \
     --max-replicas 3 \
     --max-concurrent 4 \
     --idle-timeout 600
   ```

   - **Standby Mac onboarding:** Run `bun run ngpu node join --gateway-url https://gw.example.com --cluster-token "<GATEWAY_CLUSTER_TOKEN>" --vram-mb 65536` on any secondary Mac to join `mac-pool` outbound over `wss://gw.example.com/internal/tunnel`.
   - **Multi-Mac Thunderbolt gang pooling (`gang://`):** To pool unified memory across two or more Thunderbolt-cabled Macs for 70B+ `--engine mlx` or `mistral-rs` models, register `--kind remote-node --endpoint-url "gang://mac-0,mac-1?transport=auto"`, push the MLX checkpoint directory (`ngpu models push --engine mlx --file <mlx-dir> ...`), and join each Mac with `--peer-addr 169.254.10.<n>` (plus `--rdma-device rdma_en2` on macOS 26.2+ Thunderbolt 5 RDMA hosts; Thunderbolt 3/4 hosts negotiate TCP `ring` automatically). Each Mac loads its share of the directory with `mlx-lm`'s server, which you [install on every Mac](./local-development.md#install-mlx-lm-on-every-mac); where it is missing, the start fails and the request goes to `runpod-prod`. Collective traffic stays strictly on the local Thunderbolt cable while `/v1/*` streams traverse Rank `0`'s outbound `wss://` tunnel. If any member Mac sleeps or disconnects, the Gateway immediately fences surviving siblings back to `0 MB` and fails over to `runpod-prod`.
   - **Local-first burst & crash-safe leases:** Requests wake connected standby Macs or Thunderbolt gangs first; when local nodes are offline or all active workers reach `--max-concurrent`, the Gateway bursts onto `runpod-prod` up to `--max-replicas` and records cloud `worker_leases` in PostgreSQL so Gateway restarts never leak billed cloud GPUs.

   - **When a GPU is sold out (`--fallback-instance-types`):** A provider can run out of a GPU at any moment, even while its page still shows it as available. The Gateway then orders the others in the list from left to right, until the provider accepts one. Every start begins with `--instance-type` again, so name the GPU that you prefer there.
   - **What to check before you name a GPU:** Its memory has to be at least `--vram-mb`, and nearGPU doesn't check that. [RunPod](https://docs.runpod.io/references/gpu-types) and [AWS](https://docs.aws.amazon.com/ec2/latest/instancetypes/ac.html) list the memory of each type. `--max-concurrent` is the same for every GPU in the list, so choose it for the slowest one.
   - **RunPod and AWS in one deployment:** The list is for all cloud providers of the deployment, so name the types of both, such as `--fallback-providers runpod-prod,aws-us-east --instance-type "NVIDIA RTX A6000" --fallback-instance-types "NVIDIA L40S,g6e.xlarge"`. The Gateway goes through the whole list at one provider before it turns to the next, and each provider refuses the names that it doesn't know. So for an AWS name, `ngpu fleet` shows a refusal by RunPod with the status `422`, and that is normal. There is one exception: two OpenStack clouds that use the same name for different machines can't share a deployment.
   - **Changing the list:** Delete the deployment with `ngpu deployments delete <id>` and create it again. The model and its weights stay.

4. **Issue Scoped or Provider-Pinned `ngpu_sk_...` API Keys for Your Harnesses:**

   ```bash
   # Uses the deployment's local-first -> cloud-failover order
   bun run ngpu keys create --name laptop-opencode --models qwen3-coder-30b

   # Optional: pin a dedicated harness or CI key strictly to one cloud provider
   bun run ngpu keys create --name ci-runpod --models qwen3-coder-30b --provider runpod-prod
   ```

   Point `OpenCode`, `Pi`, or `fx` at `https://gw.example.com/v1` with that `ngpu_sk_...` key, or switch backends per session via `qwen3-coder-30b@runpod-prod` or `x-ngpu-provider: runpod-prod` (see [`harnesses.md`](./harnesses.md)).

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
     --instance-type "NVIDIA RTX A6000" \
     --adapters org-repo-lora:0.85
   ```

3. **In-Place Model Updates, Apple Silicon `--engine splash`, & Extra Engine Flags:**
   Adjust context windows, speculative decoding, engine backends, or custom flags in place without re-seeding weights (applied automatically on the next wake after idle unload):

   ```bash
   bun run ngpu models update qwen3-coder-30b \
     --context-length 131072 \
     --extra-arg --reasoning-effort \
     --extra-arg low
   ```

   On single-Mac Apple Silicon standby nodes, you can also register or switch models to `--engine splash` (`SPLASH_BIN`) with an uploaded `.safetensors` draft directory (`--spec-draft-file <draft-dir>`) for persistent SSD prefix caching across scale-to-zero cycles (see [Opt-in Splash engine](./local-development.md#opt-in-splash-engine-on-a-single-apple-silicon-mac---engine-splash)).

4. **Domain-Calibrated `imatrix` Quantization & Fine-Tuning Gated on `@neargpu/bench`:**
   `infra/containers/worker-cuda.Dockerfile` bundles `llama-imatrix`, `llama-quantize`, and `llama-finetune` alongside `neargpu-node-agent` so you can run calibration or fine-tuning jobs on either a local Metal Mac or an ephemeral CUDA container (using `BF16`/`F16` base weights for production `imatrix` runs) and gate promotion via `bun run ngpu adapt gate` (see [`benchmarks.md`](./benchmarks.md)).

---

## 8. Verify Live Fleet, Enriched Usage Telemetry & Hosted Benchmarks

Inspect connected standby nodes, active cloud leases, cached prompt token hit rates, TTFT, and `tok/s` by provider or engine:

```bash
bun run ngpu fleet
bun run ngpu usage --model qwen3-coder-30b --provider runpod-prod --engine llama-server
```

`ngpu fleet` lists every rented machine until its provider has confirmed that it is deleted, so this is the place to look for a GPU that still costs money:

```text
Warm workers: 0 | Standby nodes: 0 | Cloud machines: 1
  [cloud]   k7x2m9 provider=runpod-prod instanceType="NVIDIA L40S" state=deleting model=qwen3-coder-30b worker=wrk-7f2c... error="HTTP status client error (401 Unauthorized) for url (https://api.runpod.io/v2/pods/k7x2m9)"
```

A machine is `starting` until its worker has joined, `ready` as long as the worker takes requests, and `reconnecting` while the Gateway waits for a worker that has lost its connection. After that it is `deleting`.

A machine that is `deleting` with an `error` could not be deleted yet. The Gateway tries again on its own, at first after 5 seconds and later every 5 minutes. If the error can't go away by itself, for example because the API key was revoked, delete the machine at the provider yourself. The first value of the line is its ID there. Then delete its record with [`DELETE /internal/leases/:workerId`](./api-reference.md#internal-control-plane-endpoints-x-internal-secret) and restart the Gateway, which would otherwise go on trying.

### Why a start has failed

`ngpu fleet` also shows what has not worked at the last start of each model, even if the start has succeeded in the end. In this example, no Mac was free, RunPod has refused the first GPU, and the worker on the second one isn't allowed to read the model:

```text
Warm workers: 0 | Standby nodes: 0 | Cloud machines: 1
  [cloud]   p3v8q1 provider=runpod-prod instanceType="NVIDIA L40S" state=starting model=qwen3-coder-30b worker=wrk-c41d... error="The worker has reported: S3 GetObject failed for s3://inference-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf.manifest.json: 403 Forbidden, AccessDenied: Access Denied. The provider says: 1 restart, last exit code 1"
  [failed]  model=qwen3-coder-30b provider=mac-pool 54s ago: no connected idle standby node with >= 24576 MiB VRAM
  [failed]  model=qwen3-coder-30b provider=runpod-prod instanceType="NVIDIA RTX A6000" 53s ago: 400 Bad Request: <what RunPod says about it>
```

A machine that is `starting` with an `error` has a worker that has failed. The Gateway goes on waiting, because the provider may start the worker again: RunPod does that up to three times. Once the machine has ended, or `WORKER_JOIN_TIMEOUT_SEC` is over, a `[failed]` line says the same.

The reason in such a line begins with the status of the provider's answer, with the error code of AWS, or with what has become of the machine:

| Reason                                                                          | What it means                                                                | What you can do                                                                                            |
| :------------------------------------------------------------------------------ | :--------------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------- |
| `400` or another status up to `499`, or `InsufficientInstanceCapacity` from AWS | The GPU is sold out, or the provider doesn't know the name                   | Name another GPU, or correct the name                                                                      |
| `401`, `403`, or `UnauthorizedOperation` from AWS                               | The provider doesn't accept your key, or the key lacks a permission          | Check the key at the provider                                                                              |
| `402`                                                                           | Your credit at the provider is used up                                       | Add credit                                                                                                 |
| `429`                                                                           | The provider got too many calls                                              | Wait a moment                                                                                              |
| `no answer within 30 seconds`, `no clear answer`, `500` or higher               | The provider has a problem, or the Gateway can't reach it                    | Look at the provider's status page                                                                         |
| `the machine has ended before its worker had joined`                            | The worker has failed for good, or the provider couldn't deliver the machine | Look for the rest of the reason in the next table                                                          |
| `the worker has not joined within 180 seconds`                                  | The worker has failed, or it needed more time                                | Look for the rest of the reason in the next table. If it names no failure, raise `WORKER_JOIN_TIMEOUT_SEC` |

If a machine was started, the reason then says what its worker has reported, and what the provider says about the machine. To correct a model, use `ngpu models update`, which also uploads another file with `--file` and `--s3-uri`. To correct a provider, register it again under a new ID, and create its deployments with that ID.

| Reason                                                                                         | What it means                                                                                                                                                    | What you can do                                                                                                                               |
| :--------------------------------------------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------------------------- | :-------------------------------------------------------------------------------------------------------------------------------------------- |
| `S3 GetObject failed` with `Unauthorized`, `InvalidAccessKeyId` or `SignatureDoesNotMatch`     | The storage doesn't accept the provider's storage keys                                                                                                           | Correct the provider's `--s3-access-key-id` and `--s3-secret-access-key`                                                                      |
| `S3 GetObject failed` with `AccessDenied`                                                      | The keys aren't allowed to read this file. Amazon S3 also says so about a missing file, if they aren't allowed to list the bucket                                | Allow the keys to read the bucket, or correct the model's `--s3-uri`                                                                          |
| `S3 GetObject failed` with `NoSuchKey` or `NoSuchBucket`                                       | There is no model at this address                                                                                                                                | Upload the file, or correct the model's `--s3-uri`                                                                                            |
| `S3 GetObject failed` with a problem of the network, or `is not the manifest of a model`       | A rented machine doesn't find your storage at the provider's `--s3-endpoint-url`                                                                                 | Correct the provider's `--s3-endpoint-url`                                                                                                    |
| `out of memory`                                                                                | The model doesn't fit into the memory of the GPU                                                                                                                 | Name a larger GPU in the deployment, or lower the model's `--context-length`                                                                  |
| `model is corrupted or incomplete`, or `invalid magic characters`                              | The model file was cut off, or it is no GGUF file                                                                                                                | Download it again, compare its size with the original, and upload it again                                                                    |
| `invalid argument`, or `error while handling argument`                                         | `llama-server` doesn't know one of the model's flags, or the flag has a wrong value                                                                              | Correct the model's `--extra-arg`                                                                                                             |
| `timed out waiting for engine readiness`                                                       | The engine needed more than three minutes to load the model                                                                                                      | Use [an image of your own](#use-an-image-of-your-own), with the line `ENV ENGINE_READY_TIMEOUT_SEC=600` in its Dockerfile                     |
| `signal: 9 (SIGKILL)`, or `last exit code 137`                                                 | The system of the machine has ended the engine or the worker, mostly because its main memory was full                                                            | Name a machine with more main memory                                                                                                          |
| `The worker has reported nothing to` an address                                                | The worker couldn't reach your Gateway there, it has never run, or it was still loading when the time was over. A worker image from 0.3.0 or older never reports | Open the address with `/health` at its end from another network. If that works, look at the machine's log at the provider, if it still has it |
| `Client.InstanceInitiatedShutdown` from AWS                                                    | The instance has shut itself down, because its worker has ended or could not be started                                                                          | Look at what the worker has reported                                                                                                          |
| Other words of the provider, such as `No valid host was found` or `Client.VolumeLimitExceeded` | The provider took the order, but couldn't deliver the machine                                                                                                    | Name another type, or ask the provider for a higher limit                                                                                     |

The reply to the client names the same providers and types with the first part of the reason. It leaves out what the provider and the worker have written, because that can be about your account or your files. If such a text repeats a secret of the order, such as a storage key, `ngpu fleet` and the Gateway's log only say that the message was left out.

The next start of the model replaces the list, and a restart of the Gateway clears it. The Gateway's log keeps the reasons.

### Run a benchmark

Because public sign-up is closed on a hosted Control Plane, issue a scoped benchmark key once (`bun run ngpu keys create --name bench --models qwen3-coder-30b`) and pass `--api-key` and `--api-key-id` when running `@neargpu/bench` (`local-polyglot`, `swebench`, or `session-replay` across `1,2,4` concurrent streams). The run reads the usage with the login that `ngpu login` has stored, so use the same `--control-plane-url` as there:

```bash
bun run bench \
  --suite session-replay \
  --streams 1,2,4 \
  --model qwen3-coder-30b \
  --provider runpod-prod \
  --gateway-url https://gw.example.com \
  --control-plane-url https://cp.example.com \
  --api-key "<ngpu_sk_...>" \
  --api-key-id "<key-uuid>"
```
