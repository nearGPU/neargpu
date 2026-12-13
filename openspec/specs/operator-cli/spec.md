# operator-cli Specification

## Purpose

Provides an operator command-line interface (`@neargpu/cli`, `ngpu`) for operator authentication, model weight sharding and catalog registration, provider and deployment configuration, scoped API key lifecycle, remote Metal node onboarding, and live fleet/usage inspection.

## Requirements

### Requirement: Operator Authentication and Configuration Persistence
The CLI SHALL support authenticating against a local or cloud Control Plane via Better Auth email sign-in/sign-up or OAuth 2.0 Device Authorization (`deviceAuthorization`), persisting the session token and endpoint URLs in a user-scoped configuration file with `0600` permissions.

#### Scenario: Logging in to the Control Plane and saving operator credentials
- **WHEN** an operator runs `ngpu login` with email credentials or device-code approval against a Control Plane URL
- **THEN** the CLI SHALL store the resulting Bearer session token and target URLs in `~/.config/neargpu/config.json` with `0600` permissions

### Requirement: One-Command Model Push and Topology Management
The CLI SHALL expose commands to seed local model files into S3/R2 and register catalog records (`ngpu models push`, `ngpu models list`), manage compute providers (`ngpu providers add`, `ngpu providers list`), create deployments with optional fallback providers (`ngpu deployments create`, `ngpu deployments list`), and issue, list, or revoke harness API keys (`ngpu keys create`, `ngpu keys list`, `ngpu keys revoke`).

#### Scenario: Pushing a GGUF model to S3 and registering a deployment
- **WHEN** an authenticated operator runs `ngpu models push` with a local `.gguf` file and `s3://` destination followed by `ngpu deployments create`
- **THEN** the CLI SHALL invoke `neargpu-node-agent seed-s3`, register the model via `POST /api/v1/models`, and bind the deployment via `POST /api/v1/deployments`

### Requirement: Remote Node Join and Fleet Observability Commands
The CLI SHALL provide `ngpu node join` to launch `neargpu-node-agent standby` connected to the Gateway's `/internal/tunnel` endpoint, along with `ngpu fleet` and `ngpu usage` to inspect active workers and token/latency telemetry.

#### Scenario: Joining a secondary Mac as a standby Metal node
- **WHEN** an operator runs `ngpu node join --gateway-url <ws_or_https_url> --cluster-token <secret>` on a separate machine
- **THEN** the CLI SHALL start `neargpu-node-agent standby` connected outbound to `/internal/tunnel` without opening inbound listening ports
