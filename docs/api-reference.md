# API & Environment Reference

This document specifies all HTTP endpoints and environment variables across the **Control Plane** (`apps/control-plane`), **Scale-to-Zero Gateway** (`crates/gateway`), **Worker Sidecar** (`crates/node-agent`), and **Local EC2 Reconciler** (`crates/local-reconciler`).

---

## 1. Control Plane API (`:3001` locally)

The Control Plane manages operator authentication, scoped `ngpu_sk_...` API keys, AES-256-GCM encrypted provider credentials, model catalogs, scale-to-zero deployment topologies, and usage telemetry.

### Authentication Modes

- **Catalog Routes (`/api/v1/*`):** Every request needs the login of an operator, which is a Better Auth session in `Authorization: Bearer <SESSION_TOKEN>` or in the session cookie. Without one the answer is `401 Unauthorized`, whatever the method, and also when there is no such route. An `ngpu_sk_...` API key is not a login. `GET /api/v1/models` and `GET /api/v1/deployments` accept `x-internal-secret: <INTERNAL_CONTROL_SECRET>` as well, because the Gateway reads these two lists.
- **Internal Gateway Routes (`/internal/*`):** Require `x-internal-secret: <INTERNAL_CONTROL_SECRET>` (returns `403 Forbidden` on mismatch).

### Request Bodies

Every `POST` and `PATCH` under `/api/v1` needs a body in JSON, even if it is only `{}`. The answer is `400 Bad Request`, and nothing changes, if the body is empty, isn't valid JSON, or has a field that the route doesn't know. So a misspelled `allowedModels` can't give a key for all models. The answer names the field:

```json
{
  "error": {
    "formErrors": ["Unrecognized key: \"allowedModles\""],
    "fieldErrors": {}
  }
}
```

An unknown field inside another object is under `fieldErrors`, for example as `"credentials": ["Unrecognized key: \"apikey\""]`.

---

### `GET /health`

Health probe for container orchestrators and serverless runtimes.

```json
{
  "status": "ok",
  "service": "neargpu-control-plane"
}
```

---

### `GET | POST /api/auth/*`

Mounted **Better Auth** endpoints (`bearer`, `organization`, and `deviceAuthorization` plugins enabled).

**Sign up an operator & retrieve a Bearer session token:**

```bash
curl -i -X POST http://127.0.0.1:3001/api/auth/sign-up/email \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Operator",
    "email": "operator@example.com",
    "password": "replace-with-strong-password"
  }'
```

Use the `token` field from the JSON response (or the `set-auth-token` response header) as `Authorization: Bearer <SESSION_TOKEN>` for the routes under `/api/v1`.

Only the first account can sign up. After that the answer is `403` with the code `SIGN_UP_CLOSED`, because every account is an operator with full access to the catalog and the models. Set `ALLOW_SIGN_UP=1` while a teammate signs up. A local server that seeds its defaults keeps sign-up open.

**Sign in an existing operator:**

```bash
curl -X POST http://127.0.0.1:3001/api/auth/sign-in/email \
  -H "Content-Type: application/json" \
  -d '{
    "email": "operator@example.com",
    "password": "replace-with-strong-password"
  }'
```

---

### `POST /api/v1/keys`

Issues a scoped `ngpu_sk_...` API key for coding harnesses and inference clients. Only the SHA-256 digest is persisted in PostgreSQL; the plaintext `rawKey` is returned once (`201 Created`).

**Request (`Authorization: Bearer <SESSION_TOKEN>`):**

```json
{
  "name": "laptop-opencode",
  "allowedModels": ["qwen-coder"],
  "providerId": "mac-studio-standby",
  "organizationId": "org_optional"
}
```

_(Omit `allowedModels` or pass `["*"]` to allow access to all deployed models; omit `providerId` to use each model's default deployment topology rather than pinning the key to a specific compute provider. `organizationId` must be an organization that you belong to; any other id returns `400`.)_

**Response (`201 Created`):**

```json
{
  "id": "b15d907a-1a42-4c0c-9a91-82b5a2fd8a10",
  "name": "laptop-opencode",
  "prefix": "ngpu_sk_a1b2c",
  "providerId": "mac-studio-standby",
  "rawKey": "ngpu_sk_a1b2c3d4..."
}
```

---

### `GET /api/v1/keys` & `DELETE /api/v1/keys/:id`

Lists (`GET`) or revokes (`DELETE`) the authenticated operator's `ngpu_sk_` API keys (`Authorization: Bearer <SESSION_TOKEN>`). Each listed key includes its `allowedModels` and optional pinned `providerId` (`null` when unpinned). Secret SHA-256 digests and raw keys are never returned on `GET /api/v1/keys`. Once revoked, `POST /internal/verify-key` returns `{"valid": false}`.

```bash
curl http://127.0.0.1:3001/api/v1/keys \
  -H "Authorization: Bearer <SESSION_TOKEN>"

curl -X DELETE http://127.0.0.1:3001/api/v1/keys/b15d907a-1a42-4c0c-9a91-82b5a2fd8a10 \
  -H "Authorization: Bearer <SESSION_TOKEN>"
```

---

### `GET /api/v1/providers`

Lists registered compute providers with `encryptedCredentials` redacted (`hasCredentials: boolean`).

```bash
curl http://127.0.0.1:3001/api/v1/providers \
  -H "Authorization: Bearer <SESSION_TOKEN>"
```

```json
{
  "providers": [
    {
      "id": "runpod-prod",
      "organizationId": null,
      "name": "RunPod Secure Cloud",
      "kind": "runpod",
      "endpointUrl": "https://api.runpod.io/v2",
      "region": "global",
      "enabled": true,
      "createdAt": "2026-12-06T12:00:00.000Z",
      "hasCredentials": true
    }
  ]
}
```

---

### `POST /api/v1/providers`

Registers a GPU compute provider and encrypts runtime provider + S3/R2 credentials at rest using WebCrypto **AES-256-GCM** (`PROVIDER_CREDENTIALS_KEY`).

- Supported `kind` values: `"aws-ec2"`, `"akash"`, `"openstack"`, `"prime-intellect"`, `"runpod"`, `"remote-node"`.
- For `"remote-node"` standby providers, `endpointUrl` is optional: omit to claim any idle standby Mac in the pool, set `"node://<nodeId>"` to bind strictly to one machine, or set `"gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]"` (at least 2 distinct member node IDs) to pool multiple Thunderbolt-cabled Macs as one scale-to-zero gang worker.

**Request (`Authorization: Bearer <SESSION_TOKEN>`):**

```json
{
  "id": "runpod-prod",
  "name": "RunPod Secure Cloud",
  "kind": "runpod",
  "endpointUrl": "https://api.runpod.io/v2",
  "region": "global",
  "enabled": true,
  "credentials": {
    "apiKey": "<PROVIDER_API_KEY>",
    "awsAccessKeyId": "<OPTIONAL_EC2_KEY_ID>",
    "awsSecretAccessKey": "<OPTIONAL_EC2_SECRET>",
    "awsSessionToken": "<OPTIONAL_EC2_SESSION_TOKEN>",
    "s3EndpointUrl": "https://<account>.r2.cloudflarestorage.com",
    "s3Region": "auto",
    "s3AccessKeyId": "<R2_OR_S3_READONLY_KEY_ID>",
    "s3SecretAccessKey": "<R2_OR_S3_READONLY_SECRET>"
  }
}
```

**Response (`201 Created`):**

```json
{
  "id": "runpod-prod",
  "hasCredentials": true
}
```

---

### `GET /api/v1/models`, `POST /api/v1/models`, `PATCH /api/v1/models/:id` & `DELETE /api/v1/models/:id`

Lists (`GET`), registers (`POST`), updates in place (`PATCH /api/v1/models/:id`), or deletes (`DELETE /api/v1/models/:id`, cascading associated deployments while preserving `usage_events`) an Open-Weights model backed by S3/R2 sharded weights.

- `format`: `"gguf"` (default) or `"safetensors"`
- `engine`: `"llama-server"` (default), `"mistral-rs"`, `"mlx"` (runs MLX checkpoint directories on `mlx-lm`'s server, or on `MLX_DISTRIBUTED_BIN` when set, and single-file weights on an OOM-guarded `llama-server`), or `"splash"` (opt-in Apple Silicon `splash serve` backend)

**`POST /api/v1/models` Request:**

```json
{
  "id": "qwen-coder",
  "displayName": "Qwen3 4B Instruct",
  "hfRepo": "unsloth/Qwen3-4B-Instruct-2507-GGUF",
  "s3Uri": "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
  "format": "gguf",
  "engine": "llama-server",
  "vramRequiredMb": 3200,
  "engineConfig": {
    "contextLength": 32768,
    "toolCallGrammar": true,
    "cacheReuseTokens": 256,
    "speculativeDecoding": {
      "mode": "ngram-mod",
      "nMin": 16,
      "nMax": 48,
      "nMatch": 12
    },
    "extraArgs": []
  }
}
```

- Optional `engineConfig.speculativeDecoding.mode`: `"ngram-mod"`, `"ngram-simple"`, `"ngram-cache"`, `"draft-simple"`, `"draft-eagle3"`, or `"draft-dflash2"` (`draftModelS3Uri` starting with `s3://` is required for `"draft-simple"`, `"draft-eagle3"`, and `"draft-dflash2"`, and has to be an uploaded folder of `.safetensors` weights for `engine: "splash"`; optional `draftSampling` accepts `"greedy"` or `"probabilistic"`).
- Optional `engineConfig.extraArgs`: up to 512 strings appended to the `llama-server`, `splash serve`, `mlx_lm.server`, or `MLX_DISTRIBUTED_BIN` command line after the generated arguments, for example `["--reasoning-effort", "low"]`. With `engine: "splash"`, `"--no-persistent-cache"` makes the worker leave out `--persistent-cache` and `--cache-dir`.
- `PATCH /api/v1/models/:id`: Accepts partial model fields (`displayName`, `hfRepo`, `s3Uri`, `format`, `engine`, `vramRequiredMb`) and partial `engineConfig` updates (`contextLength`, `toolCallGrammar`, `cacheReuseTokens`, `speculativeDecoding` or `null` to clear, and `extraArgs` or `null` to clear), returning `{"id": "<id>", "model": { ... }}` (`200 OK`, or `404` when absent).
- `DELETE /api/v1/models/:id`: Deletes the model (`{"id": "<id>", "deleted": true}`, or `404` when absent).

**Response (`201 Created` on `POST`):** `{"id": "qwen-coder"}`

---

### `GET /api/v1/adapters`, `POST /api/v1/adapters` & `DELETE /api/v1/adapters/:id`

Lists (`GET`, optional `?baseModelId=<id>`), registers (`POST`), or deletes (`DELETE`) S3/R2-backed `.gguf` LoRA adapters.

**`POST /api/v1/adapters` Request:**

```json
{
  "id": "repo-style-lora",
  "name": "Repository Style LoRA",
  "baseModelId": "qwen-coder",
  "s3Uri": "s3://inference-weights/adapters/repo-style-lora.gguf",
  "defaultScale": 1.0
}
```

**Response (`201 Created`):** `{"id": "repo-style-lora"}`

---

### `GET /api/v1/deployments`, `POST /api/v1/deployments` & `DELETE /api/v1/deployments/:id`

Lists (`GET`), creates (`POST`), or deletes (`DELETE /api/v1/deployments/:id`) a scale-to-zero binding between a `modelId` and a `providerId` (with optional `fallbackProviderIds`, `fallbackInstanceTypes` and `loraAdapters` bindings). Multiple deployments can be registered for the same `modelId` across different `providerId` backends so callers can target a specific GPU provider on demand.

**`POST /api/v1/deployments` Request:**

```json
{
  "id": "dep-qwen-coder",
  "modelId": "qwen-coder",
  "providerId": "mac-studio-standby",
  "fallbackProviderIds": ["runpod-prod"],
  "loraAdapters": [{ "id": "repo-style-lora", "scale": 0.8 }],
  "instanceType": "NVIDIA RTX A6000",
  "fallbackInstanceTypes": ["NVIDIA L40S"],
  "minReplicas": 0,
  "maxReplicas": 2,
  "maxConcurrentPerWorker": 4,
  "idleTimeoutSec": 600
}
```

`instanceType` is the name of a machine or GPU at the provider. `fallbackInstanceTypes` lists up to 32 others in the order in which the Gateway tries them after it. Without it, the list is empty. The answer to each order decides what the Gateway orders next:

| Answer of the provider                                                           | Next order                                                                     |
| :------------------------------------------------------------------------------- | :----------------------------------------------------------------------------- |
| `401`, `402` or `429`                                                            | `instanceType` at the next provider, because all types would get this answer   |
| Any other status from `400` to `499`, or `InsufficientInstanceCapacity` from EC2 | The next type at the same provider, or after the last one at the next provider |
| None in time, one that the Gateway can't read, or any other status               | `instanceType` at the next provider, because there may already be a machine    |

So one list can name the types of two clouds, such as `"NVIDIA RTX A5000"` for RunPod and `"g6.xlarge"` for EC2: each cloud refuses the names that it doesn't know. Every start begins with `instanceType` again.

**Response (`201 Created` on `POST`):** `{"id": "dep-qwen-coder"}` (`DELETE /api/v1/deployments/:id` returns `{"id": "<id>", "deleted": true}` or `404`).

---

### `GET /api/v1/jobs`, `POST /api/v1/jobs` & `PATCH /api/v1/jobs/:id`

Tracks ephemeral `imatrix-quantize` (`llama-imatrix` + `llama-quantize`) and `finetune` (`llama-finetune`) adaptation jobs and their benchmark promotion outcomes.

- `GET /api/v1/jobs`: Supports optional `?status=<pending|running|completed|failed|promoted|rejected>&baseModelId=<id>&limit=<1..500>`.
- `POST /api/v1/jobs`: Creates a job record (resolving `baseS3Uri` automatically when `baseModelId` references a cataloged model; requires `targetQuant` for `"imatrix-quantize"`).
- `PATCH /api/v1/jobs/:id`: Updates `status`, `baselineScorePct`, `candidateScorePct`, or `errorMessage`.

**`POST /api/v1/jobs` Request:**

```json
{
  "kind": "imatrix-quantize",
  "baseModelId": "qwen-coder",
  "datasetS3Uri": "s3://inference-weights/corpora/repo-calibration.txt",
  "outputS3Uri": "s3://inference-weights/adapted/qwen-coder-imatrix-q4km.gguf",
  "targetQuant": "Q4_K_M",
  "params": {
    "chunks": 32,
    "allowRequantize": false
  }
}
```

**Response (`201 Created`):** `{"id": "<uuid>", "job": { ... }}`

---

### `GET /api/v1/usage`

Returns inference telemetry events ordered newest-first (`promptTokens`, `completionTokens`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, `providerId`, `ttftMs`, `coldStartMs`, `totalLatencyMs`, `apiKeyId`, `workerId`, `deploymentId`, `modelId`).

**Optional Query Parameters:**

- `apiKeyId`: Filter events attributed to a specific `ngpu_sk_` key UUID (used by `@neargpu/bench` for per-run scorecard attribution).
- `modelId`: Filter events targeting a specific model ID.
- `providerId`: Filter events served by a specific compute provider ID.
- `engine`: Filter events served by a specific engine (`llama-server`, `splash`, `mlx`, or `mistral-rs`).
- `limit`: Integer between `1` and `1000` (default `50`).

```bash
curl "http://127.0.0.1:3001/api/v1/usage?apiKeyId=b15d907a-1a42-4c0c-9a91-82b5a2fd8a10&engine=splash&limit=100" \
  -H "Authorization: Bearer <SESSION_TOKEN>"
```

---

### Internal Control Plane Endpoints (`x-internal-secret`)

Used exclusively by the Rust Gateway:

| Method & Path                        | Description                                                                                                                                                                                                                                                                                                                                                                      |
| :----------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `POST /internal/verify-key`          | Verifies `{ "token": "ngpu_sk_..." }` (or a Better Auth session Bearer token) and returns `{ valid, keyId, userId, allowedModels, providerId }`. Cached in the Gateway for 60 seconds.                                                                                                                                                                                           |
| `GET /internal/deployments/:modelId` | Resolves `{ deployment, model, provider, fallbackProviders, loraAdapters }` for `:modelId` (with optional `?providerId=<id>` filtering across dedicated deployments or hybrid fallback providers, returning `404` when unconfigured).                                                                                                                                            |
| `GET /internal/leases`               | Lists the lease of every rented machine with the decrypted record of its `provider`, so that a restarting Gateway can use or delete the machine. `inferenceBaseUrl` is empty until the worker has joined and once the machine is being deleted, `deploymentId` is `null` once the deployment has been deleted, and `provider` is `null` when its credentials can't be decrypted. |
| `POST /internal/leases`              | Writes the lease of a rented machine, or replaces the one with the same `workerId` (`workerId`, `modelId`, `providerId`, `providerInstanceId`, optional `deploymentId`, `inferenceBaseUrl`, `joinTokenHash` (SHA-256, 64 hex digits), `engine`, `idleTimeoutSec`).                                                                                                               |
| `DELETE /internal/leases/:workerId`  | Deletes a lease, once the provider has confirmed that the machine is deleted. Nothing else deletes leases.                                                                                                                                                                                                                                                                       |
| `POST /internal/usage`               | Records per-request `promptTokens`, `completionTokens`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, `providerId`, `ttftMs` (`0` for non-streaming), `coldStartMs`, and `totalLatencyMs`.                                                                                                                                                |

---

## 2. Rust Scale-to-Zero Gateway API (`:8080` public, `:8081` internal)

### Client Authentication

All `/v1/*` inference endpoints accept either header format so OpenAI-compatible and Anthropic-compatible clients work out of the box:

- `Authorization: Bearer ngpu_sk_...`
- `x-api-key: ngpu_sk_...`

If the key's `allowedModels` list does not include the requested `model` (and is not `["*"]`), the Gateway returns `403 Forbidden`.

When the Gateway can't check the key, for example because the Control Plane has not answered within 30 seconds, the request gets status `502`. The reason is in the Gateway's log.

### Names of Models and Providers

A request names its model in `model`, such as `qwen-coder`, and can choose one of the model's providers: in the same field, as in `qwen-coder@runpod-prod`, or else in the header `x-ngpu-provider`. Without either, the provider of the API key counts, and then the default of the deployment (see [`harnesses.md`](./harnesses.md#5-targeting-specific-gpu-backends-modelprovider-key-pinning--headers)).

The Gateway removes spaces around a name and otherwise takes it literally, whatever characters it contains. If there is no deployment for exactly this model and this provider, no worker starts. The request fails with status `503` and `unknown or unconfigured model`, or with the same message in the stream if it has begun.

The header has to be UTF-8. Otherwise the request gets status `400`, because without the header it would go to another provider.

---

### `GET /health`

Unauthenticated readiness check:

```json
{
  "status": "ok",
  "service": "neargpu-gateway"
}
```

---

### `GET /v1/models`

Returns an OpenAI-compatible model list filtered to the models authorized for the caller's API key:

```bash
curl http://127.0.0.1:8080/v1/models \
  -H "Authorization: Bearer ngpu_sk_local_dev_harness_key_0001"
```

Each model is followed by one name for each of its providers, such as `qwen-coder@runpod-prod`, if the key may use that provider.

The Gateway reads the models and the deployments from the Control Plane, with `INTERNAL_CONTROL_SECRET`. When it can't read one of the two, the request gets status `502`, and the reason is in the Gateway's log. An empty list means that the key may use none of the models.

---

### `POST /v1/chat/completions`

OpenAI Chat Completions endpoint supporting both JSON (`"stream": false`) and Server-Sent Events (`"stream": true`), structured tool definitions (`tools`), and sticky prefix-hash KV cache routing.

**Cold-Start Behavior:**

- **Streaming (`"stream": true`) while scaled to zero:** Immediately responds `200 OK` with `Content-Type: text/event-stream`, sends `: keepalive waking private gpu worker\n\n` followed by `: keepalive loading model weights\n\n` every `1.5s` while single-flight provisioning completes, then seamlessly pipes `data: {...}` token deltas from the worker while recording `ttftMs`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, and `providerId`.
- **Non-streaming (`"stream": false`) while scaled to zero:** Holds the HTTP connection until the worker registers, executes the completion, records exact `promptTokens`, `completionTokens`, `cachedTokens`, any engine-reported `promptTokPerSec`/`generationTokPerSec`, and `ttftMs: 0` alongside `totalLatencyMs`, and returns the JSON response.
- **Concurrent requests during cold start:** Coalesced onto a single `Notify` wake barrier so only one GPU instance is spawned per cold burst.

**Errors in a stream:** A streamed request can fail after its `200 OK`, because the engine does not start, refuses the request, or stops in the middle of the reply. The stream then ends with `data: {"error": {"message": "...", "type": "neargpu_gateway_error"}}` and without `data: [DONE]`.

**When no worker starts:** The error message names each provider and instance type that the Gateway has tried, with the status of the answer, such as `400 Bad Request`, or with EC2's error code. If a machine was started in vain, the message says that it has ended before its worker had joined, or that the worker has not joined in time. Without streaming, the reply has the status `503`. The provider's own message can be about your account, so the client doesn't get it: it is in `ngpu fleet` and in the Gateway's log.

```bash
curl -N http://127.0.0.1:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ngpu_sk_local_dev_harness_key_0001" \
  -d '{
    "model": "qwen-coder",
    "stream": true,
    "messages": [
      {"role": "system", "content": "You are a concise systems engineer."},
      {"role": "user", "content": "Explain prefix-hash KV cache affinity in two sentences."}
    ]
  }'
```

---

### `POST /v1/messages` & `POST /v1/messages/count_tokens`

Anthropic Messages wire-protocol endpoints proxied through the same scale-to-zero coordinator, cold-start SSE `: keepalive` framing, and sticky KV router (preserving any `anthropic-version` request header). When a streamed request fails after its `200 OK`, the stream ends with `event: error` and `{"type": "error", "error": {"type": "api_error", "message": "..."}}`.

```bash
curl http://127.0.0.1:8080/v1/messages \
  -H "Content-Type: application/json" \
  -H "x-api-key: ngpu_sk_local_dev_harness_key_0001" \
  -H "anthropic-version: 2023-06-01" \
  -d '{
    "model": "qwen-coder",
    "max_tokens": 256,
    "messages": [{"role": "user", "content": "Reply with PONG."}]
  }'
```

---

### Worker Control Routes (`/internal/*` on `:8080` and `:8081`)

Mounted on both the internal listener (`GATEWAY_INTERNAL_ADDR`) and public ingress (`GATEWAY_PUBLIC_ADDR`) so remote cloud GPU pods can register outbound over HTTPS without opening inbound firewall ports on workers.

Every `/internal/*` route requires `x-cluster-token: <GATEWAY_CLUSTER_TOKEN>` (`401 Unauthorized` if missing or invalid, without consuming pending join tokens).

| Method & Path                                     | Purpose                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| :------------------------------------------------ | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /internal/bootstrap/{join_token}`            | Looks up the `WorkerBootstrapPayload` for a pending instance (used by `local-reconciler` when emulated EC2 `DescribeInstanceAttribute` is unavailable).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `POST /internal/nodes/register`                   | Consumes the one-time `join_token` and marks the GPU worker `READY` in the warm routing pool. Replaying a consumed `join_token` returns `401 Unauthorized`. The Gateway takes only the worker's address (`http://` or `https://`) from the request. It goes by its own records for the worker ID, model and deployment.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `POST /internal/nodes/start-failed`               | Takes `joinToken` and `reason` from the worker of a new machine that could not fetch its model or start its engine. The Gateway shows the last reason as `startError`, and goes on waiting, because the provider may start the worker again. It answers `404` if it doesn't wait for this worker, and `413` if the request has more than 16 KiB.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| `POST /internal/nodes/heartbeat`                  | Updates worker liveness (`every 5s` from `neargpu-node-agent`).                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `GET /internal/fleet`                             | Returns the live warm `workers` (`workerId`, `providerInstanceId`, `modelId`, `inferenceBaseUrl`, `inFlight`, `idleMs`), the connected `standbyNodes`, and as `cloudMachines` every rented machine until its provider has confirmed its deletion: `workerId`, `modelId`, `providerId`, `providerKind`, `providerInstanceId` (missing until the provider has returned it), `instanceType` (missing if the machine was ordered before the last restart of the Gateway), `state` (`starting`, `ready`, `reconnecting` or `deleting`), `startError` and `deletionError`. `startError` is there only while the machine is `starting`, and holds what its worker has last reported and what the provider says about the machine. `deletionError` is there if the last attempt to delete the machine has failed. `failedAttempts` lists what has not worked at the last start of each model, see below. |
| `GET /internal/tunnel`                            | Upgrades outbound reverse-WebSocket connections from `neargpu-node-agent standby` or NAT-isolated GPU workers. A cloud worker shows its `join_token` when it joins and whenever it comes back. The Gateway ends its connection with code `1008` if nobody needs the worker any more, and with `1013` if it should try again later.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `GET /internal/s3-overflow/{bucket}/{shard_file}` | Streams local-emulator overflow weight shards (`*.part.*`) from `GATEWAY_S3_OVERFLOW_DIR` so secondary Macs can pull `>256 MiB` models without manual copies.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |

The `failedAttempts` of `GET /internal/fleet` are what has not worked at the last start of each model, also if that start has succeeded in the end:

- `modelId`, `providerId` and `providerKind`.
- `instanceType`: what the Gateway has ordered. It is missing if there was no order, for example because no standby Mac was free.
- `agoMs`: how many milliseconds ago the attempt has failed.
- `reason`: the status of the provider's answer or EC2's error code with the provider's own message, or what else has gone wrong. For a machine whose worker has not joined, it says whether the machine has ended or the time was over, what the worker has last reported or at which address the Gateway has waited for a report, and what the provider has last said about the machine.

The next start of the model replaces them. The Gateway keeps them in memory, so a restart clears them.

---

## 3. Worker Sidecar CLI (`neargpu-node-agent`)

1. **Seed local `.gguf` / `.safetensors` files or MLX checkpoint directories into S3 or Cloudflare R2 (concurrent 16 MiB shards + `.manifest.json`):**
   ```bash
   neargpu-node-agent seed-s3 <local_model_file_or_dir> s3://<bucket>/<key>
   ```
2. **One-shot adaptation job executor (`imatrix-quantize` or `finetune`):**
   ```bash
   neargpu-node-agent run-job [--file] <job_json_or_path>
   ```
3. **Standby reverse-WebSocket GPU worker mode:**
   ```bash
   neargpu-node-agent standby --gateway-url <url> --cluster-token <token> --node-id <id> --vram-mb <mb> [--peer-addr <ip>] [--rdma-device <iface>] [--once]
   ```
4. **Worker daemon mode (invoked automatically inside GPU instances/containers):**
   Reads `WORKER_BOOTSTRAP_JSON`, verifies/downloads sharded base, speculative draft, and LoRA weights (unpacking tar-backed MLX checkpoint directories and fetching missing local-emulator overflow shards from `/internal/s3-overflow`) into `WORKER_CACHE_DIR`, starts `llama-server`, `splash serve`, `mistralrs`, `mlx-lm`'s server, or `MLX_DISTRIBUTED_BIN`, registers outbound with `/internal/nodes/register`, and heartbeats until terminated. If it can't fetch the model or start the engine, it sends the reason to `/internal/nodes/start-failed`, waits for the answer for at most 10 seconds, and exits with status `1`. If `llama-server` has ended during its start, the reason contains its first lines about an error.

   With `WORKER_USE_TUNNEL=1` it connects to `/internal/tunnel` instead. When that connection breaks, it keeps the engine loaded and connects again. It exits with status `0` when the Gateway refuses it, when its engine has ended, when it receives `SIGTERM`, or when it has had no connection for as long as the idle timeout of its deployment.

### Operator CLI (`ngpu` / `bun run ngpu`) Subcommands & Catalog Flags

Every command that reads or changes the catalog needs a login, the lists and `ngpu usage` included. `ngpu login` stores one. It ends after seven days without use, and `ngpu` then asks you to log in again.

The configuration file holds the addresses of the Control Plane and the Gateway, the login and the cluster token. `ngpu` sends the stored login only to the Control Plane in the file, and the stored cluster token only to the Gateway in the file. Scheme, host and port have to be the same, so `localhost` doesn't stand for `127.0.0.1`. With another address, for example from `--control-plane-url`, it leaves the stored secret out and says where that one belongs. A login from `--token` or `NGPU_TOKEN`, and a cluster token from `--cluster-token` or `NGPU_CLUSTER_TOKEN`, go to the address in use. If you work with several installations, keep one file for each, with `--config` or `NGPU_CONFIG_PATH`.

`ngpu` checks the whole command before it sends or starts anything. It refuses a flag that the command doesn't have, and lists those that it has. It also refuses a flag with an empty value, anything but digits where a whole number belongs (such as `10m` or `1.9`), and a word too many, such as a second ID. A value can begin with a dash. Only one that is itself a flag of `ngpu` needs an equals sign, as in `--password=--json`. `--extra-arg` takes whatever comes next, and every one counts. Of any other flag, the last one counts.

`ngpu` prints names, addresses and errors as plain text: a character in them that a terminal would obey appears by its number, such as `U+001B`. With `--json`, lists and answers keep such characters, because programs read them.

- **`ngpu login`**: Authenticates via Better Auth email/password (`--email`, `--password`, optional `--name`, `--sign-up`) or browser device authorization (`--device`), saving credentials to `~/.config/neargpu/config.json` (`0600` permissions; override with `--config` or `NGPU_CONFIG_PATH`). With another Gateway address, it removes the stored cluster token, unless you pass the new one with `--cluster-token`.
- **`ngpu providers list | add`**: Lists registered compute providers or adds a provider (`--id`, `--name`, `--kind <aws-ec2|akash|openstack|prime-intellect|runpod|remote-node>`, optional `--endpoint-url`, `--region`, `--api-key`, `--aws-access-key-id`, `--aws-secret-access-key`, `--aws-session-token`, `--s3-endpoint-url`, `--s3-region`, `--s3-access-key-id`, `--s3-secret-access-key`).
- **`ngpu models list | push`**: Lists catalog models or uploads/registers a model, accepting `--id <id>`, `--s3-uri <s3://bucket/key>`, `--file <local_file_or_dir>` (or `--skip-seed`), `--engine <llama-server|mistral-rs|mlx|splash>`, `--format <gguf|safetensors>`, `--vram-mb <mb>`, `--context-length <tokens>`, `--cache-reuse-tokens <tokens>`, repeatable `--extra-arg <arg>`, and speculative flags `--spec-type <ngram-mod|ngram-simple|ngram-cache|draft-simple|draft-eagle3|draft-dflash2>`, `--spec-ngram-min`, `--spec-ngram-max`, `--spec-ngram-match`, `--spec-draft-file`, `--spec-draft-s3-uri`, `--spec-draft-min`, `--spec-draft-max`, and `--spec-draft-sampling <greedy|probabilistic>`.
- **`ngpu models update <modelId>`**: Updates an existing catalog model in place (`PATCH /api/v1/models/:id`), accepting any subset of `--name`, `--hf-repo`, `--file` + `--s3-uri`, `--engine`, `--format`, `--vram-mb`, `--context-length`, `--cache-reuse-tokens`, `--spec-type ...` (or `--clear-spec` to remove speculative decoding), and repeatable `--extra-arg <arg>` (or `--clear-extra-args` to clear extra engine arguments). Changes take effect on the next worker wake.
- **`ngpu models delete <modelId>`**: Deletes a model (`DELETE /api/v1/models/:id`), cascading its deployments while preserving historical `usage_events`.
- **`ngpu adapters list | push | delete`**: Lists (`--base-model`), uploads/registers (`--id`, `--s3-uri`, `--file` or `--skip-seed`, `--base-model`, `--default-scale`), or deletes S3/R2-backed `.gguf` LoRA adapters.
- **`ngpu deployments list | create | delete`**: Lists, creates (`--id`, `--model`, `--provider`, optional `--fallback-providers <id1,id2>`, `--adapters <id[:scale],...>`, `--instance-type <type>`, `--fallback-instance-types <type1,type2>` (only together with `--instance-type`), `--min-replicas`, `--max-replicas`, `--max-concurrent`, `--idle-timeout`), or deletes (`ngpu deployments delete <deploymentId>`) scale-to-zero deployments while preserving historical `usage_events`.
- **`ngpu adapt quantize | finetune | jobs | gate`**: Runs domain-calibrated `imatrix` quantization (`quantize`) or LoRA/checkpoint adaptation (`finetune`) through `neargpu-node-agent run-job`, inspects tracked jobs (`jobs --status ...`), and enforces `@neargpu/bench` scorecard non-regression (`gate --baseline ... --candidate ... --max-regression-pct 0`). Only `quantize` has `--target-quant`, `--chunks` and `--allow-requantize`, and only `finetune` has `--epochs` and `--learning-rate`.
- **`ngpu keys list | create | revoke`**: Lists, creates (`--name`, `--models <id1,id2>`, optional `--provider <providerId>`, `--org <orgId>`), or revokes (`revoke <keyId>`) scoped `ngpu_sk_...` harness keys.
- **`ngpu node join`**: Launches `neargpu-node-agent standby` outbound to `--gateway-url` with `--cluster-token`, `--node-id`, `--vram-mb`, optional Thunderbolt `--peer-addr` and `--rdma-device`, `--cache-dir`, and `--once`.
- **`ngpu fleet`**: Queries `GET /internal/fleet` (`x-cluster-token`) to display warm workers, in-flight request counts, idle timers, connected standby/gang nodes, and every rented machine with its provider, its ID there, its instance type, its state, and an `error` if its worker has failed during the start (`startError`) or the machine could not be deleted (`deletionError`). Below them, it shows what has not worked at the last start of each model, with the reason.
- **`ngpu usage`**: Queries `GET /api/v1/usage` with optional `--model <modelId>`, `--provider <providerId>`, `--engine <llama-server|mistral-rs|mlx|splash>`, `--key-id <apiKeyId>`, `--limit <n>`, and `--json`, summarizing prompt/completion/cached tokens, cache hit percentage, streaming-only average TTFT, average prompt and generation `tok/s`, and observed engines.
- **`ngpu config`**: Shows the path of the configuration file, the two addresses in use, and whether there is a login for them. It also says which stored secret is left out, and why.

---

## 4. Environment Variables Reference

### Control Plane (`apps/control-plane`)

The defaults of the secrets are in the source code, so they only apply to a standalone server that seeds the local defaults. Elsewhere (Vercel, Cloudflare Workers, or `SEED_LOCAL_DEFAULTS=0`), `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET` are required. While one is missing, the standalone server doesn't start, and the other two answer every request with `500` and the variable's name. A blank value or one of the defaults counts as missing, and `PROVIDER_CREDENTIALS_KEY` is checked the same way when it is set.

| Variable                   | Default (Dev)                                               | Description                                                                                                                                             |
| :------------------------- | :---------------------------------------------------------- | :------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `DATABASE_URL`             | `../../.data/pglite` (`memory://` on Fluid Compute)         | `postgresql://...` (Neon Serverless), or a folder / `memory://` (PGlite). Only one Control Plane at a time can use a folder.                            |
| `CONTROL_PLANE_HOST`       | `127.0.0.1` (`0.0.0.0` in container)                        | Bind address for standalone Bun server (`src/server.ts`).                                                                                               |
| `CONTROL_PLANE_PORT`       | `3001`                                                      | Listen port for standalone Bun server (`src/server.ts`).                                                                                                |
| `BETTER_AUTH_SECRET`       | a value from the source                                     | Secret used by Better Auth to sign sessions and tokens (`32+` chars in prod).                                                                           |
| `BETTER_AUTH_URL`          | `http://127.0.0.1:3001` (or request origin)                 | Canonical public URL of the Control Plane.                                                                                                              |
| `PROVIDER_CREDENTIALS_KEY` | Falls back to `BETTER_AUTH_SECRET`                          | Secret used to derive the WebCrypto AES-256-GCM key encrypting provider/S3 credentials.                                                                 |
| `INTERNAL_CONTROL_SECRET`  | `dev-internal-gateway-secret`                               | Shared secret of the Gateway, for `/internal/*` and for the lists of models and deployments.                                                            |
| `ALLOW_SIGN_UP`            | unset                                                       | Set to `"1"` to let anyone sign up. Otherwise only the first account can, except on a server that seeds the local defaults.                             |
| `AUTO_BOOTSTRAP_SCHEMA`    | unset                                                       | Set to `"1"` on Vercel Fluid Compute or Cloudflare Workers to run idempotent DDL migrations on startup. Needed for the first request after each update. |
| `SEED_LOCAL_DEFAULTS`      | enabled (`"0"` in container)                                | Set to `"0"` to skip seeding the local catalog, operator account, and bootstrap dev key (preserves existing key revocation state across restarts).      |
| `BOOTSTRAP_DEV_API_KEY`    | `ngpu_sk_local_dev_harness_key_0001`                        | Deterministic local harness key seeded when `SEED_LOCAL_DEFAULTS != "0"`.                                                                               |
| `DEFAULT_MODEL_S3_URI`     | `s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf` | Default `s3Uri` seeded for `qwen-coder` in local mode.                                                                                                  |
| `DEFAULT_IDLE_TIMEOUT_SEC` | `600`                                                       | Default `idleTimeoutSec` seeded for `dep-qwen-coder-local`.                                                                                             |

### Gateway & Provisioner (`crates/gateway`, `crates/provisioner`)

| Variable                                                                                 | Default                                         | Description                                                                                                                                                  |
| :--------------------------------------------------------------------------------------- | :---------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GATEWAY_PUBLIC_ADDR`                                                                    | `127.0.0.1:8080`                                | Bind address for public `/v1/*` and `/internal/*` ingress.                                                                                                   |
| `GATEWAY_INTERNAL_ADDR`                                                                  | `127.0.0.1:8081`                                | Bind address for dedicated internal worker control listener.                                                                                                 |
| `CONTROL_PLANE_URL`                                                                      | `http://127.0.0.1:3001`                         | Base URL of the Control Plane. A call to it fails when no complete answer has arrived after 30 seconds.                                                      |
| `INTERNAL_CONTROL_SECRET`                                                                | `dev-internal-gateway-secret`                   | Shared secret sent in `x-internal-secret` to the Control Plane.                                                                                              |
| `GATEWAY_PUBLIC_CONTROL_URL`                                                             | `http://<GATEWAY_INTERNAL_ADDR>`                | Public/VPC URL injected into `WorkerBootstrapPayload` so remote GPU workers reach the Gateway.                                                               |
| `GATEWAY_CLUSTER_TOKEN`                                                                  | none                                            | Shared secret that every worker sends in `x-cluster-token` on `/internal/*`. The Gateway doesn't start while it is unset or blank.                           |
| `WORKER_CONTAINER_IMAGE`                                                                 | `ghcr.io/neargpu/worker-cuda:<version>`         | Container image that cloud GPU providers start. The default is the published image of the Gateway's own version.                                             |
| `S3_ENDPOINT_URL`                                                                        | Provider's `s3EndpointUrl` / `AWS_ENDPOINT_URL` | Global fallback S3/R2 endpoint URL if not set on the provider's credentials.                                                                                 |
| `GATEWAY_S3_OVERFLOW_DIR`                                                                | `.data/s3-overflow`                             | Local directory served by `GET /internal/s3-overflow/{bucket}/{shard_file}` for emulator runs.                                                               |
| `COLD_START_TIMEOUT_SEC`                                                                 | `300`                                           | Maximum seconds an incoming request waits for cold-start GPU provisioning and readiness, or for a cloud worker that has lost its tunnel.                     |
| `STANDBY_SPAWN_TIMEOUT_SEC`                                                              | `300`                                           | Maximum seconds the Gateway waits for a standby node or `gang://` members to reply ready. A node then gives up the start, but goes on downloading the model. |
| `ENGINE_STOP_TIMEOUT_SEC`                                                                | `20`                                            | Maximum seconds the Gateway waits for `EngineStopped` after sending `StopEngine`.                                                                            |
| `UPSTREAM_HEADER_TIMEOUT_SEC`                                                            | `600`                                           | Maximum seconds the Gateway waits for initial HTTP response headers from a warm worker.                                                                      |
| `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`                                                       | `300`                                           | Maximum seconds of silence between streamed response chunks before ending a stalled stream.                                                                  |
| `WORKER_JOIN_TIMEOUT_SEC`                                                                | `180`                                           | Maximum seconds that the worker of a new cloud machine has to join. Then the Gateway deletes the machine, or earlier if the provider says that it has ended. |
| `WORKER_RECONNECT_TIMEOUT_SEC`                                                           | `60`                                            | Seconds the Gateway keeps the machine of a cloud worker that has lost its tunnel. Requests wait for the worker meanwhile. `0` deletes the machine at once.   |
| `IDLE_TIMEOUT_OVERRIDE_SEC`                                                              | unset                                           | Overrides per-deployment `idleTimeoutSec` (used in fast scale-to-zero E2E tests).                                                                            |
| `AWS_ENDPOINT_URL`                                                                       | unset                                           | Custom AWS EC2/S3 endpoint (e.g., `https://127.0.0.1:9297` for `aws/aws-emulator`).                                                                          |
| `AWS_CA_BUNDLE`                                                                          | Auto-detects `.data/aws-emulator/9297/ca.pem`   | Custom PEM CA bundle path for self-signed S3/EC2 endpoints. The default counts only for an endpoint on the same machine.                                     |
| `AWS_GPU_WORKER_AMI`                                                                     | `ami-0123456789abcdef0`                         | AMI ID launched by `AwsEc2Provider` on real AWS EC2 GPU instances.                                                                                           |
| `OS_GPU_IMAGE_ID`                                                                        | `ubuntu-24.04-cuda-node-agent`                  | Glance image ID/name booted by `OpenStackProvider`.                                                                                                          |
| `RUNPOD_MIN_CUDA_VERSION`                                                                | `12.8`                                          | Lowest CUDA version that a RunPod host may offer. The default is what the worker image needs. Blank accepts any host, for an image without CUDA.             |
| `RUNPOD_API_KEY` / `AKASH_CONSOLE_API_KEY` / `OS_AUTH_TOKEN` / `PRIME_INTELLECT_API_KEY` | Provider DB record                              | Optional env fallbacks when encrypted credentials are omitted from the provider DB row.                                                                      |

### Worker Sidecar & Local Reconciler (`crates/node-agent`, `crates/local-reconciler`)

| Variable                           | Default                                                     | Description                                                                                                                                    |
| :--------------------------------- | :---------------------------------------------------------- | :--------------------------------------------------------------------------------------------------------------------------------------------- |
| `WORKER_BOOTSTRAP_JSON`            | _(required in daemon mode)_                                 | Serialized `WorkerBootstrapPayload` injected by the GPU provider or `cloud-init`.                                                              |
| `PROVIDER_INSTANCE_ID`             | `local-<uuid>`                                              | Cloud/host instance identifier reported by `neargpu-node-agent` in daemon mode when registering with the Gateway.                              |
| `WORKER_USE_TUNNEL`                | unset (`"1"` in cloud GPU containers)                       | Set to `"1"` to connect ephemeral cloud workers outbound over `/internal/tunnel` instead of registering a direct HTTP callback URL.            |
| `WORKER_CACHE_DIR`                 | `.data/worker-cache`                                        | Local NVMe/disk directory caching reassembled model weights + `.manifest.json`. The worker trusts what it finds there.                         |
| `AWS_REGION`                       | `us-east-1`                                                 | Fallback AWS/S3 region used by `neargpu-node-agent` (`seed-s3`, `run-job`) and `neargpu-local-reconciler`.                                     |
| `LLAMA_SERVER_BIN`                 | `/opt/homebrew/bin/llama-server` or `llama-server`          | Path to the `llama.cpp` server binary.                                                                                                         |
| `LLAMA_IMATRIX_BIN`                | `/opt/homebrew/bin/llama-imatrix` or `/app/llama-imatrix`   | Path to `llama-imatrix` used by `neargpu-node-agent run-job` (`imatrix-quantize`).                                                             |
| `LLAMA_QUANTIZE_BIN`               | `/opt/homebrew/bin/llama-quantize` or `/app/llama-quantize` | Path to `llama-quantize` used by `neargpu-node-agent run-job` (`imatrix-quantize`).                                                            |
| `LLAMA_FINETUNE_BIN`               | `/opt/homebrew/bin/llama-finetune` or `/app/llama-finetune` | Path to `llama-finetune` used by `neargpu-node-agent run-job` (`finetune`).                                                                    |
| `MISTRALRS_BIN`                    | `mistralrs`                                                 | Path to the `mistral.rs` binary when `engine = "mistral-rs"`.                                                                                  |
| `SPLASH_BIN`                       | `/opt/homebrew/bin/splash` or `splash`                      | Path to the `splash` binary when `engine = "splash"` (`splash serve` on Apple Silicon).                                                        |
| `SPLASH_SOFT_RELEASE`              | unset                                                       | Set to `"1"` to call `POST /v1/memory/release` on `splash serve` before graceful `SIGTERM` stop.                                               |
| `ENGINE_READY_TIMEOUT_SEC`         | `300` (`splash`), `180` (other engines)                     | Maximum seconds `neargpu-node-agent` waits for the local engine to load its model and answer the health probe with `2xx`.                      |
| `ENGINE_STOP_GRACE_SEC`            | `12`                                                        | Seconds a worker gives its engine to flush disk caches and exit after `SIGTERM` before `SIGKILL`. The local reconciler gives workers 5 more.   |
| `UPSTREAM_HEADER_TIMEOUT_SEC`      | `600`                                                       | Maximum seconds `neargpu-node-agent` waits for initial HTTP response headers from the local engine on tunnelled requests.                      |
| `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` | `300`                                                       | Maximum seconds of silence between streamed response chunks from the local engine before terminating a stalled stream.                         |
| `MLX_DISTRIBUTED_BIN`              | unset                                                       | Optional custom program that splits an `engine = "mlx"` model across a gang, instead of `mlx-lm`'s server.                                     |
| `MLX_PYTHON_BIN`                   | `python3`                                                   | Python interpreter that runs `engine = "mlx"` checkpoint directories. It needs `mlx-lm` 0.32 or later.                                         |
| `MLX_ALLOW_UNSHARDED_FALLBACK`     | unset                                                       | Set to `"1"` to bypass the Rank `0` single-node VRAM OOM guard when running an unsharded `llama-server` gang fallback in single-Mac emulation. |
| `NODE_AGENT_BIN`                   | `neargpu-node-agent` in `PATH`                              | Worker program that `ngpu` starts, same as `--node-agent-bin`. The local reconciler starts it too, by default from `./target/debug`.           |
| `GATEWAY_CONTROL_URL`              | `http://127.0.0.1:8080`                                     | Gateway URL that `neargpu-node-agent standby` dials (same as `--gateway-url`).                                                                 |
| `TUNNEL_CA_BUNDLE`                 | `AWS_CA_BUNDLE`                                             | PEM file with extra certificates that `neargpu-node-agent` trusts when the Gateway URL is `https://` with a private certificate.               |
| `NODE_ID`                          | `standby-<random>`                                          | Node id reported by `neargpu-node-agent standby` (same as `--node-id`).                                                                        |
| `NODE_VRAM_MB`                     | `32768`                                                     | GPU memory in MiB advertised by `neargpu-node-agent standby` (same as `--vram-mb`).                                                            |
| `NODE_PEER_ADDR`                   | unset                                                       | Thunderbolt Bridge or LAN peer IP advertised by `neargpu-node-agent standby` for `gang://` collectives (same as `--peer-addr`).                |
| `NODE_RDMA_DEVICE`                 | unset                                                       | Thunderbolt 5 RDMA interface name (for example, `rdma_en2`) advertised by `neargpu-node-agent standby` (same as `--rdma-device`).              |
| `STANDBY_CONNECT_ONCE`             | unset                                                       | Set to `"1"` to exit instead of reconnecting when the standby tunnel closes (same as `--once`).                                                |

### Operator CLI (`packages/cli`)

A flag comes before its variable, and the variable before the configuration file.

| Variable                 | Default                                                    | Description                                                            |
| :----------------------- | :--------------------------------------------------------- | :--------------------------------------------------------------------- |
| `NGPU_CONFIG_PATH`       | `~/.config/neargpu/config.json`                            | Configuration file, which `ngpu login` writes (same as `--config`).    |
| `NGPU_CONTROL_PLANE_URL` | the one in the file, or `http://127.0.0.1:3001`            | Address of the Control Plane (same as `--control-plane-url`).          |
| `NGPU_GATEWAY_URL`       | the one in the file, or `http://127.0.0.1:8080`            | Address of the Gateway (same as `--gateway-url`).                      |
| `NGPU_TOKEN`             | the login in the file, if it belongs to this Control Plane | Login, sent to the Control Plane in use (same as `--token`).           |
| `NGPU_CLUSTER_TOKEN`     | the token in the file, if it belongs to this Gateway       | Cluster token, sent to the Gateway in use (same as `--cluster-token`). |

### Addresses That Redirect

The Gateway, the workers and the local reconciler follow a redirect only while scheme, host and port stay the same. Any other redirect fails the call, and nothing is sent to the new address, because these calls carry secrets and prompts. The log names the server that the address leads to.

So `CONTROL_PLANE_URL`, `GATEWAY_PUBLIC_CONTROL_URL` and `GATEWAY_CONTROL_URL` have to be the addresses that answer themselves. When a server only redirects from `http://` to `https://`, use its address with `https://`. Never go the other way, because the secrets would then travel unencrypted. To see whether an address redirects, run `curl -sI <address>` and look for a line with `location:`.

`ngpu` follows no redirect at all, and its error names the server too. The advice above also holds for the two addresses that `ngpu config` shows.

The rule of the Gateway also holds for the endpoints of cloud providers. Section 6 of [`cloud-deployment.md`](./cloud-deployment.md) says how to change one.
