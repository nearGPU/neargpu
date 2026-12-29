# Control Plane Specification Delta

## MODIFIED Requirements

### Requirement: Filterable Usage Querying and TTFT Persistence
The control plane SHALL persist `ttft_ms`, `provider_id`, `engine`, `engine_version`, `cached_tokens`, `prompt_tok_per_sec`, and `generation_tok_per_sec` on `usage_events` via idempotent schema migration, accept their camelCase equivalents on `POST /internal/usage`, and support optional `apiKeyId`, `modelId`, `providerId`, `engine`, and `limit` query parameters on `GET /api/v1/usage`.

#### Scenario: Filtering usage telemetry by scoped benchmark API key
- **WHEN** a benchmark runner queries `GET /api/v1/usage?apiKeyId=key-bench-1&limit=100`
- **THEN** the control plane SHALL return only `usage_events` rows matching `api_key_id = 'key-bench-1'` up to 100 rows, including `promptTokens`, `completionTokens`, `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, `providerId`, `ttftMs`, `coldStartMs`, and `totalLatencyMs`

#### Scenario: Filtering usage events by engine and provider across an upgraded database
- **WHEN** `bootstrapSchema` runs on an existing `usage_events` table and an operator queries `GET /api/v1/usage?engine=splash&providerId=mac-studio`
- **THEN** the new columns SHALL be added idempotently with safe defaults and `GET /api/v1/usage` SHALL return only rows matching `engine = 'splash'` and `provider_id = 'mac-studio'`
