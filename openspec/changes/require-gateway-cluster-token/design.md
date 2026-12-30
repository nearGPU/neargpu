# Design

## Context

See `proposal.md` for the motivation and the delta specs for the behavior. The Gateway mounts `/internal/*` on both listeners, so that remote workers can register over the public one. `verify_cluster_token` returned `true` when no token was configured. The Control Plane already refuses to host without its secrets.

## Goals / Non-Goals

**Goals:**

- No Gateway runs whose worker routes are open to everyone.
- The operator learns from the first line which variable is missing.

**Non-Goals:**

- A Gateway that works without any configuration. The quickstart passes a token.

## Decisions

### 1. Refuse to start, on every address

- **Decision**: The Gateway stops before it listens, whatever address it would listen on.
- **Alternatives considered**:
  - A warning in the log. Rejected: a Gateway that otherwise works hides it.
  - Requiring the token only on addresses other than localhost. Rejected: a tunnel publishes a Gateway that listens on localhost, and the cloud guide describes one.
  - Making up a random token. Rejected: the workers need the same one, and the operator would have to look for it in the log.

### 2. The coordinator gets a token, not an option

- **Decision**: `ScaleToZeroCoordinator::new` takes a `String`. The one place that reads the environment refuses a missing value, and the comparison has no case left that lets everyone in.

### 3. The Cloudflare wrapper checks first

- **Decision**: The wrapper answers `500` before it starts the container. Otherwise it would wait for a container that has stopped, and answer that it didn't get ready in time.

## Risks / Trade-offs

- **[Risk] A Gateway without the token doesn't start after the update** → **Mitigation**: That is the purpose, and the message says what to set and where. Its workers have to send the same token.

## Migration Plan

1. Set `GATEWAY_CLUSTER_TOKEN` to a random value on the Gateway, on every worker and in the CLI.
2. Update the Gateway.
