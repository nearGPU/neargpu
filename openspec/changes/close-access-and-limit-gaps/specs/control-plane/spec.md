# Spec Delta

## ADDED Requirements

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
- **THEN** the control plane SHALL return them with the same fields as before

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

## MODIFIED Requirements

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
