# control-plane Specification

## Purpose
Provides a hosting-portable control plane for user/organization authentication, scoped inference API key lifecycle, model and provider catalogs, deployment topology resolution, and token usage persistence across offline embedded PostgreSQL and serverless cloud PostgreSQL.

## Requirements

### Requirement: Portable PostgreSQL Persistence
The database layer SHALL expose a unified Drizzle PostgreSQL schema capable of running against embedded PGlite storage when `DATABASE_URL` specifies a local path or `memory://`, and against Neon serverless PostgreSQL when `DATABASE_URL` specifies a `postgres://` or `postgresql://` connection string.

#### Scenario: Offline schema bootstrap with PGlite
- **WHEN** the control plane initializes with `DATABASE_URL=memory://` or a local filesystem directory without network connectivity
- **THEN** it SHALL initialize all authentication, provider, model, deployment, and usage tables in PGlite using the same PostgreSQL column definitions used in cloud deployments

### Requirement: Scoped Harness API Key Issuance and Verification
The control plane SHALL authenticate operators via Better Auth (`bearer`, `organization`, and `deviceAuthorization` plugins) and allow authenticated users to issue SHA-256 hashed `ngpu_sk_` API keys scoped to allowed model IDs.

#### Scenario: Issuing and verifying a model-scoped API key
- **WHEN** an authenticated user calls `POST /api/v1/keys` with `allowedModels: ["qwen-coder"]` and the gateway subsequently posts that raw token to `POST /internal/verify-key` with a valid internal secret
- **THEN** the control plane SHALL store only the SHA-256 digest in PostgreSQL and return `valid: true` along with `allowedModels: ["qwen-coder"]`

#### Scenario: Rejecting invalid or unauthenticated tokens
- **WHEN** `POST /internal/verify-key` is called with an unknown or revoked `ngpu_sk_` key
- **THEN** the control plane SHALL return `valid: false`

### Requirement: Deployment Topology Resolution and Usage Ledger
The control plane SHALL resolve complete deployment, model, engine configuration, decrypted compute provider credentials, and optional S3/R2 storage endpoint overrides for a target `modelId` via `GET /internal/deployments/:modelId`, and persist cold-start, time-to-first-token (`ttftMs`), and token telemetry via `POST /internal/usage`.

#### Scenario: Gateway queries deployment topology during cold start
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder` with a valid `x-internal-secret` header
- **THEN** the control plane SHALL return the deployment scaling bounds, idle timeout, S3 weight URI, S3/R2 storage endpoint override, engine parameters, target compute provider endpoint, and decrypted provider runtime credentials

### Requirement: Encrypted Provider Credential Storage and Registration
The control plane SHALL allow authenticated operators to register compute providers and deployments via `POST /api/v1/providers` and `POST /api/v1/deployments`, encrypting provider API credentials at rest with AES-256-GCM before storing `encrypted_credentials` and redacting secrets from `GET /api/v1/providers` responses.

#### Scenario: Registering a cloud GPU provider with secret credentials
- **WHEN** an authenticated operator posts provider credentials to `POST /api/v1/providers`
- **THEN** the control plane SHALL persist AES-256-GCM ciphertext in `compute_providers.encrypted_credentials` and omit raw credentials from `GET /api/v1/providers`

### Requirement: Filterable Usage Querying and TTFT Persistence
The control plane SHALL persist `ttft_ms`, `provider_id`, `engine`, `engine_version`, `cached_tokens`, `prompt_tok_per_sec`, and `generation_tok_per_sec` on `usage_events` via idempotent schema migration, accept their camelCase equivalents on `POST /internal/usage`, and support optional `apiKeyId`, `modelId`, `providerId`, `engine`, and `limit` query parameters on `GET /api/v1/usage`.

#### Scenario: Filtering usage telemetry by scoped benchmark API key
- **WHEN** a benchmark runner queries `GET /api/v1/usage?apiKeyId=key-bench-1&limit=100` with the login of an operator
- **THEN** the control plane SHALL return only `usage_events` rows matching `api_key_id = 'key-bench-1'` up to 100 rows, including `promptTokens`, `completionTokens`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, `providerId`, `ttftMs`, `coldStartMs`, and `totalLatencyMs`

#### Scenario: Filtering usage events by engine and provider across an upgraded database
- **WHEN** `bootstrapSchema` runs on an existing `usage_events` table and an operator queries `GET /api/v1/usage?engine=splash&providerId=mac-studio`
- **THEN** the new columns SHALL be added idempotently with safe defaults and `GET /api/v1/usage` SHALL return only rows matching `engine = 'splash'` and `provider_id = 'mac-studio'`

### Requirement: Fallback Provider Topologies and Persistent Worker Leases
The control plane SHALL accept `"remote-node"` providers, store `fallbackProviderIds` and `maxConcurrentPerWorker` on deployments, return decrypted ordered `fallbackProviders` alongside the primary provider on `GET /internal/deployments/:modelId`, and expose `x-internal-secret`-protected `GET /internal/leases`, `POST /internal/leases`, and `DELETE /internal/leases/:workerId` endpoints backed by PostgreSQL.

#### Scenario: Resolving ordered fallback providers and persisting a worker lease
- **WHEN** a deployment is registered with `providerId: "mac-studio"` and `fallbackProviderIds: ["runpod-prod"]` and the gateway queries `GET /internal/deployments/:modelId` and posts an active lease to `POST /internal/leases`
- **THEN** the control plane SHALL return both the primary and fallback provider records and persist the lease until `DELETE /internal/leases/:workerId` is called

### Requirement: API Key Listing and Revocation
The control plane SHALL allow authenticated operators to list their issued `ngpu_sk_` API keys with secret hashes redacted via `GET /api/v1/keys` and revoke a key via `DELETE /api/v1/keys/:id`.

#### Scenario: Revoking an active harness API key
- **WHEN** an authenticated operator calls `DELETE /api/v1/keys/:id` for one of their keys and the gateway subsequently verifies that raw token via `POST /internal/verify-key`
- **THEN** the control plane SHALL disable the key and return `valid: false`

### Requirement: Speculative Decoding Configuration and LoRA Adapter Catalog
The control plane SHALL validate structured `speculativeDecoding` parameters inside `models.engine_config`, store `lora_adapters` records (`id`, `name`, `base_model_id`, `s3_uri`, `default_scale`) via `GET /api/v1/adapters`, `POST /api/v1/adapters`, and `DELETE /api/v1/adapters/:id`, and return resolved LoRA adapter S3 URIs and scale factors for deployments on `GET /internal/deployments/:modelId`.

#### Scenario: Resolving deployment topology with speculative decoding and LoRA adapters
- **WHEN** a model with `speculativeDecoding.mode: "ngram-mod"` and a deployment binding a registered LoRA adapter (`scale: 0.8`) are queried via `GET /internal/deployments/:modelId`
- **THEN** the control plane SHALL return the structured `speculativeDecoding` configuration on the model record and the resolved `{ id, s3Uri, scale: 0.8 }` entry in `loraAdapters`

### Requirement: Adaptation Job Ledger and Lifecycle Endpoints
The control plane SHALL persist `adaptation_jobs` records (`id`, `kind`, `base_model_id`, `dataset_s3_uri`, `output_s3_uri`, `target_quant`, `status`, `baseline_score_pct`, `candidate_score_pct`) via idempotent schema bootstrap and expose authenticated `GET /api/v1/jobs`, `POST /api/v1/jobs`, and `PATCH /api/v1/jobs/:id` routes.

#### Scenario: Creating and updating an adaptation job through completion and promotion
- **WHEN** an authenticated operator creates an `imatrix-quantize` job via `POST /api/v1/jobs` and subsequently updates its status and benchmark scores via `PATCH /api/v1/jobs/:id`
- **THEN** the control plane SHALL persist the updated job state and return it in `GET /api/v1/jobs`

### Requirement: Provider-Filtered Deployment Topology Resolution
When `GET /internal/deployments/:modelId` includes a `providerId` query parameter, the control plane SHALL resolve a deployment whose primary `providerId` matches or promote that `providerId` when listed in `fallbackProviderIds` on a deployment for `modelId`, and SHALL return HTTP `404` when no deployment configures that provider.

#### Scenario: Resolving a dedicated deployment among multiple provider deployments for one model
- **WHEN** two deployments exist for `qwen-coder` (`providerId: "mac-studio"` and `providerId: "local-aws-emulator"`) and the gateway requests `GET /internal/deployments/qwen-coder?providerId=local-aws-emulator` with a valid internal secret
- **THEN** the control plane SHALL return the `local-aws-emulator` deployment topology and decrypted provider credentials with an empty `fallbackProviders` list

#### Scenario: Promoting a configured fallback provider on a hybrid deployment
- **WHEN** a single deployment for `qwen-coder` has `providerId: "mac-studio"` and `fallbackProviderIds: ["local-aws-emulator"]` and the gateway requests `GET /internal/deployments/qwen-coder?providerId=local-aws-emulator`
- **THEN** the control plane SHALL return `local-aws-emulator` as the primary `provider` with an empty `fallbackProviders` list so provisioning does not fail over to another backend

#### Scenario: Rejecting an unconfigured provider target for a model
- **WHEN** the gateway requests `GET /internal/deployments/qwen-coder?providerId=unconfigured-gpu` and no deployment for `qwen-coder` lists `unconfigured-gpu` as primary or fallback
- **THEN** the control plane SHALL return HTTP `404 Not Found`

### Requirement: Provider-Pinned Harness API Key Metadata
The control plane SHALL accept an optional validated `providerId` when issuing an API key via `POST /api/v1/keys`, return any pinned `providerId` in `GET /api/v1/keys`, and include `providerId` in `POST /internal/verify-key` responses.

#### Scenario: Issuing and verifying a provider-pinned harness API key
- **WHEN** an authenticated operator posts `allowedModels: ["qwen-coder"]` and `providerId: "mac-studio"` to `POST /api/v1/keys` for a registered provider and the gateway verifies the raw token via `POST /internal/verify-key`
- **THEN** the control plane SHALL return `valid: true`, `allowedModels: ["qwen-coder"]`, and `providerId: "mac-studio"`, and `GET /api/v1/keys` SHALL expose `providerId: "mac-studio"`

#### Scenario: Rejecting key issuance for an unregistered provider
- **WHEN** an authenticated operator calls `POST /api/v1/keys` with a `providerId` that does not exist in the provider catalog
- **THEN** the control plane SHALL reject the request with HTTP `400 Bad Request`

### Requirement: MLX Engine Catalog and Gang Provider Topologies
The control plane SHALL accept `"mlx"` as a valid model `engine` on `POST /api/v1/models` alongside `"llama-server"` and `"mistral-rs"`, and SHALL validate `gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]` `endpointUrl` selectors on `"remote-node"` providers requiring at least two distinct member node IDs.

#### Scenario: Registering a Thunderbolt gang provider and an MLX catalog model
- **WHEN** an authenticated operator registers a `"remote-node"` provider with `endpointUrl: "gang://mac-studio-0,mac-studio-1?transport=auto"` and registers a model with `engine: "mlx"` and `vramRequiredMb: 98304`
- **THEN** the control plane SHALL persist both records (`201 Created`) and return the `gang://` `endpointUrl` and `engine: "mlx"` on `GET /internal/deployments/:modelId`

#### Scenario: Rejecting malformed gang:// selectors with fewer than two distinct nodes
- **WHEN** an authenticated operator calls `POST /api/v1/providers` with `kind: "remote-node"` and `endpointUrl: "gang://mac-only-one"` or duplicate node IDs `endpointUrl: "gang://mac-1,mac-1"`
- **THEN** the control plane SHALL reject the request with HTTP `400 Bad Request`

### Requirement: Idempotent Local Dev-Key Bootstrap
When `SEED_LOCAL_DEFAULTS` is enabled, the control plane SHALL check whether an API key row matching the configured bootstrap key's SHA-256 digest already exists before inserting, preserving any existing row's `enabled` state across restarts.

#### Scenario: Preserving a revoked local bootstrap key across restarts
- **WHEN** `seedDefaultLocalCatalog` seeds the bootstrap dev key, an operator revokes that key via `DELETE /api/v1/keys/:id`, and `seedDefaultLocalCatalog` runs again on restart
- **THEN** no duplicate `apikey` row SHALL be inserted and `POST /internal/verify-key` for the revoked bootstrap token SHALL continue returning `valid: false`

### Requirement: Model and Deployment Update and Deletion Routes
The control plane SHALL expose authenticated `PATCH /api/v1/models/:id`, `DELETE /api/v1/models/:id`, and `DELETE /api/v1/deployments/:id` endpoints, and SHALL accept `"draft-dflash2"` (requiring `draftModelS3Uri` and optional `draftSampling`) in `speculativeDecoding`.

#### Scenario: Updating model context length, extraArgs, and DFlash-2 draft config in place
- **WHEN** an authenticated operator calls `PATCH /api/v1/models/qwen-coder` updating `vramRequiredMb`, `engineConfig.contextLength`, `engineConfig.extraArgs`, and `speculativeDecoding: { mode: "draft-dflash2", draftModelS3Uri: "s3://inference-weights/dflash2.gguf", draftSampling: "probabilistic" }`
- **THEN** the control plane SHALL persist the merged model record (`200 OK`) and return the updated fields on `GET /api/v1/models` and `GET /internal/deployments/qwen-coder`

#### Scenario: Deleting deployments and models cleanly
- **WHEN** an authenticated operator calls `DELETE /api/v1/deployments/:id` or `DELETE /api/v1/models/:id`
- **THEN** the control plane SHALL remove the target record (`200 OK`, or `404 Not Found` if absent) while preserving historical `usage_events` rows

### Requirement: Splash Engine Catalog Validation and Topology Resolution
The control plane SHALL accept `"splash"` as a valid model `engine` on `POST /api/v1/models` and `PATCH /api/v1/models/:id` alongside `"llama-server"`, `"mistral-rs"`, and `"mlx"`, keeping `"llama-server"` as the default when `engine` is omitted, and SHALL return `engine: "splash"` on `GET /api/v1/models` and `GET /internal/deployments/:modelId`.

#### Scenario: Registering and resolving an opt-in Splash catalog model
- **WHEN** an authenticated operator registers or updates a model with `engine: "splash"` and a deployment binds that model to a standby Mac provider
- **THEN** the control plane SHALL persist `engine: "splash"` and return `engine: "splash"` with any configured `speculativeDecoding.draftModelS3Uri` and `extraArgs` on `GET /internal/deployments/:modelId`

### Requirement: Closed Sign-Up After the First Account
The control plane SHALL create an account without further configuration only while no account exists, and SHALL otherwise refuse to create one with HTTP `403` and the code `SIGN_UP_CLOSED`, on every hosting entrypoint and for every way of creating a user. It SHALL allow further accounts while `ALLOW_SIGN_UP` is `1`, read from the environment or from the Worker bindings, and on a standalone server that seeds the local defaults.

#### Scenario: Signing up on a new control plane
- **WHEN** someone posts to `/api/auth/sign-up/email` and the control plane has no account
- **THEN** the control plane SHALL create the account and return a session token

#### Scenario: A stranger signs up later
- **WHEN** someone posts to `/api/auth/sign-up/email` and the control plane already has an account
- **THEN** the control plane SHALL return HTTP `403` with the code `SIGN_UP_CLOSED`, create nothing, and give the same answer whether or not the email has an account

#### Scenario: A teammate signs up
- **WHEN** the control plane runs with `ALLOW_SIGN_UP=1` and a teammate posts to `/api/auth/sign-up/email`
- **THEN** the control plane SHALL create the account

#### Scenario: Developing locally with seeded defaults
- **WHEN** the standalone server starts without `SEED_LOCAL_DEFAULTS=0` and a developer signs up next to the seeded operator
- **THEN** the control plane SHALL create the account

### Requirement: Organization Membership of Keys and Providers
The control plane SHALL accept an `organizationId` on `POST /api/v1/keys` and `POST /api/v1/providers` only when the authenticated operator is a member of that organization.

#### Scenario: Naming the operator's own organization
- **WHEN** a member of an organization posts its id to `POST /api/v1/keys` and the gateway verifies the issued key via `POST /internal/verify-key`
- **THEN** the control plane SHALL issue the key and return that `organizationId`

#### Scenario: Naming someone else's organization
- **WHEN** an authenticated operator posts the id of an organization that they don't belong to, or one that doesn't exist
- **THEN** the control plane SHALL return HTTP `400` with the same error for both and store nothing

### Requirement: Secrets of a Hosted Control Plane
On Vercel, on Cloudflare Workers and on a standalone server that doesn't seed the local defaults, the control plane SHALL serve no request while `BETTER_AUTH_SECRET` or `INTERNAL_CONTROL_SECRET` is unset, blank or a value from the source code, or while `PROVIDER_CREDENTIALS_KEY` is set to such a value. It SHALL name every variable that is missing and show no secret.

#### Scenario: A serverless deployment without the shared secret
- **WHEN** the control plane runs on Vercel or Cloudflare Workers without an `INTERNAL_CONTROL_SECRET` of its own and a request arrives at any route
- **THEN** the control plane SHALL return HTTP `500` with an error that names `INTERNAL_CONTROL_SECRET`, whatever `x-internal-secret` header the request carries

#### Scenario: A standalone server without secrets
- **WHEN** the standalone server starts with `SEED_LOCAL_DEFAULTS=0` and without `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET`
- **THEN** it SHALL exit with an error that names both before it listens or opens the database

#### Scenario: A hosted control plane with its own secrets
- **WHEN** both secrets are set, `PROVIDER_CREDENTIALS_KEY` is not, and a request to `/internal/verify-key` carries the default from the source, an empty secret or none
- **THEN** the control plane SHALL return HTTP `403`, and SHALL encrypt provider credentials with `BETTER_AUTH_SECRET`

#### Scenario: Developing locally without secrets
- **WHEN** the standalone server starts without `SEED_LOCAL_DEFAULTS=0` and without any secret
- **THEN** it SHALL start and accept the default that the gateway sends

### Requirement: Failed Queries in the Log
When a database query fails, the control plane SHALL log the statement with its placeholders and the reason that the database gave. Whichever library writes the line, it SHALL hold neither the values that the statement was sent with nor the row that the database repeats when it refuses one.

#### Scenario: The database can't be reached
- **WHEN** an operator signs in, or sends a request with a session, while the database can't be reached
- **THEN** the control plane SHALL return HTTP `500`, and its log SHALL hold the statement and the reason, but no session token, email or password

#### Scenario: The database refuses a row
- **WHEN** a unique constraint refuses an insert, on the hosted database or on the local one
- **THEN** the logged error SHALL name the code and the constraint, but not the value that is taken

### Requirement: Worker Leases From Creation to Deletion
`POST /internal/leases` SHALL accept a lease without an `inferenceBaseUrl` for a machine whose worker has not joined yet, and an optional `joinTokenHash`. The control plane SHALL keep a lease until `DELETE /internal/leases/:workerId` is called, also when its deployment is deleted before that.

#### Scenario: Recording a machine before its worker joins
- **WHEN** a lease is posted without an `inferenceBaseUrl`, and later again for the same `workerId` with one
- **THEN** `GET /internal/leases` SHALL return a single lease, at first with an empty `inferenceBaseUrl` and then with the worker's address

#### Scenario: Deleting a deployment while its machine runs
- **WHEN** a deployment is deleted while a lease refers to it
- **THEN** `GET /internal/leases` SHALL still return the lease with its provider record, and with `deploymentId: null`

#### Scenario: Starting on an existing database
- **WHEN** the control plane starts on a database in which deleting a deployment still deletes its leases
- **THEN** it SHALL change that and keep the existing leases

### Requirement: Fallback Instance Types of a Deployment
`POST /api/v1/deployments` SHALL accept `fallbackInstanceTypes`, an ordered list of up to 32 instance types to try after `instanceType`. Without it, the list SHALL be empty. The control plane SHALL return the list with the deployment on `GET /api/v1/deployments` and `GET /internal/deployments/:modelId`.

#### Scenario: Creating a deployment with several instance types
- **WHEN** an authenticated operator posts a deployment with `instanceType: "NVIDIA RTX A5000"` and `fallbackInstanceTypes: ["NVIDIA GeForce RTX 4090", "g6.xlarge"]`
- **THEN** `GET /internal/deployments/:modelId` SHALL return both fields, with the names in the same order

#### Scenario: A deployment from before the update
- **WHEN** the control plane starts on a database whose deployments have no such list
- **THEN** it SHALL return them with their `instanceType` and an empty `fallbackInstanceTypes`

#### Scenario: A list that is too long
- **WHEN** a deployment is posted with 33 names in `fallbackInstanceTypes`, or with an empty name
- **THEN** the control plane SHALL answer with status `400` and SHALL NOT create the deployment

### Requirement: Login for Every Catalog Route
The control plane SHALL answer every request under `/api/v1` with HTTP `401` unless it carries the login of an operator, whatever the method, and also when no such route exists. An API key SHALL NOT count as a login. `GET /health` and the routes under `/api/auth` and `/internal` SHALL keep their own rules.

#### Scenario: A stranger reads the catalog
- **WHEN** someone without a login requests the providers, models, adapters, deployments, jobs or usage
- **THEN** the control plane SHALL return HTTP `401` and nothing from the database

#### Scenario: An API key instead of a login
- **WHEN** a client sends a valid `ngpu_sk_` key as the bearer token of `GET /api/v1/usage`
- **THEN** the control plane SHALL return HTTP `401`

#### Scenario: An operator reads the catalog
- **WHEN** an operator requests the same lists with their login
- **THEN** the control plane SHALL return them

#### Scenario: A route that is added later
- **WHEN** a route is added under `/api/v1` without a check of its own, and someone without a login requests it
- **THEN** the control plane SHALL return HTTP `401`

### Requirement: Catalog Lists for the Gateway
`GET /api/v1/models` and `GET /api/v1/deployments` SHALL also accept the internal secret in `x-internal-secret` in place of a login. No other route under `/api/v1` SHALL accept it.

#### Scenario: The gateway lists the models
- **WHEN** the gateway requests one of the two lists with the valid internal secret and no login
- **THEN** the control plane SHALL return the list

#### Scenario: The internal secret on another route
- **WHEN** a request to `GET /api/v1/usage` or `POST /api/v1/models` carries the valid internal secret and no login
- **THEN** the control plane SHALL return HTTP `401`

### Requirement: Refused Request Bodies
The control plane SHALL answer a `POST`, `PUT` or `PATCH` request under `/api/v1` with HTTP `400` and change nothing if its body is empty, is not valid JSON, or has a field that the route doesn't know, also inside another object. The answer SHALL name an unknown field but not its value. The routes under `/internal` SHALL ignore unknown fields.

#### Scenario: A misspelled field
- **WHEN** an operator posts `{"name": "laptop", "allowedModles": ["qwen-coder"]}` to `POST /api/v1/keys`
- **THEN** the control plane SHALL return HTTP `400` with an error that names `allowedModles`, and SHALL NOT issue a key

#### Scenario: A misspelled field inside another object
- **WHEN** an operator posts a provider with `credentials: {"apikey": "<secret>"}` to `POST /api/v1/providers`
- **THEN** the control plane SHALL return HTTP `400` with an error that names `apikey` but not the secret, and SHALL NOT register the provider

#### Scenario: A body that can't be parsed
- **WHEN** an operator posts nothing, or `{"allowedModels": ["qwen-coder"],}`, to `POST /api/v1/keys`
- **THEN** the control plane SHALL return HTTP `400` and SHALL NOT issue a key

#### Scenario: An empty object
- **WHEN** an operator posts `{}` to `POST /api/v1/keys`
- **THEN** the control plane SHALL issue a key with the documented defaults

#### Scenario: A newer gateway
- **WHEN** the gateway posts a lease with a field that the control plane doesn't know
- **THEN** the control plane SHALL store the lease and ignore the field

### Requirement: One Control Plane for Each Database Folder
A standalone Control Plane with a built-in database SHALL lock the database's folder before it opens the database, and until its process ends, however it ends. If another Control Plane has locked the folder, it SHALL end without opening the database, with a message that names the folder. It SHALL also end without opening the database if its port is taken. If the folder cannot be locked for another reason, it SHALL warn and start.

#### Scenario: A second start on the same folder
- **WHEN** a Control Plane is started with the database folder of another one that is running, on the same or on another port
- **THEN** it SHALL end with a message that names the folder, and the accounts SHALL still be there after the first one has been restarted

#### Scenario: Two first starts at the same moment
- **WHEN** two Control Planes are started at the same moment with a folder that does not exist yet
- **THEN** one of them SHALL create the database, and the other one SHALL end with that message

#### Scenario: Two containers that share the folder
- **WHEN** a Control Plane is started in a container while another one has been running for some time in a second container, and the two share nothing but the database folder
- **THEN** it SHALL end with that message

#### Scenario: An update while the old version is running
- **WHEN** a Control Plane is started while one of version 0.4.0, which has no lock, is running with the same folder and the same port
- **THEN** it SHALL end with a message that names the port, and the accounts SHALL still be there once the old one has been stopped and the new one has been started again

#### Scenario: A start after a crash
- **WHEN** the Control Plane that used the folder was killed, and another one is started
- **THEN** it SHALL open the database without waiting, and without anyone having to remove a file
