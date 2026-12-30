# Proposal

## Why

The Control Plane falls back to secrets that are written in its source code when `BETTER_AUTH_SECRET`, `INTERNAL_CONTROL_SECRET` or `PROVIDER_CREDENTIALS_KEY` isn't set, and it doesn't say so. A hosted Control Plane whose operator forgot `INTERNAL_CONTROL_SECRET` works, because the Gateway falls back to the same value, but anyone who knows that value can call `/internal/*` and read the cloud credentials of every provider in plain text. An empty variable is worse: a request with an empty `x-internal-secret` header is enough.

## What Changes

- **No default secrets on a hosted Control Plane (`apps/control-plane`)**: on Vercel, on Cloudflare Workers and on a standalone server with `SEED_LOCAL_DEFAULTS=0`, `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET` are required. While one is unset, blank or a value from the source, the standalone server doesn't start, and the other two answer every request with `500` and the names of the missing variables. `PROVIDER_CREDENTIALS_KEY` still falls back to `BETTER_AUTH_SECRET` when it is unset, and is checked the same way when it is set.
- **The app takes its secrets from its caller**: `createAuth` and `createControlPlaneApp` no longer read them from the environment or fall back to a default, so the type checker finds an entrypoint that forgets one.
- **BREAKING** for hosted Control Planes that run without these secrets: they stop working until the secrets are set.
- **Non-Goals**:
  - Local development. A server that seeds the local defaults keeps working without any configuration.
  - `GATEWAY_CLUSTER_TOKEN` and the Gateway's own default for `INTERNAL_CONTROL_SECRET`, which a Control Plane with a secret of its own refuses.
  - Changing the key of credentials that are already stored.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `control-plane`: Which secrets a hosted Control Plane needs before it serves a request.

## Impact

- **Control Plane (`apps/control-plane`)**: a new `src/secrets.ts` with `src/secrets.test.ts`, and `src/index.ts`, `src/worker.ts`, `src/server.ts`, `src/auth.ts` and `src/app.ts`. No schema change.
- **Documentation**: `docs/cloud-deployment.md`, `docs/api-reference.md`, `docs/local-development.md` and `AGENTS.md`.
