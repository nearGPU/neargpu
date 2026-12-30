# Design

## Context

See `proposal.md` for the motivation and the delta spec for the behavior. Three entrypoints build the same app: `server.ts` (Bun), `index.ts` (Vercel) and `worker.ts` (Cloudflare Workers, which reads only its `env` bindings). `createAuth` and `createControlPlaneApp` each read `process.env` and end in a default from the source. The Gateway (`crates/gateway/src/main.rs`) has the same default for `INTERNAL_CONTROL_SECRET`, so a stack without any configuration works on one machine.

## Goals / Non-Goals

**Goals:**

- A Control Plane that others can reach never runs on a secret that is in the source.
- The operator learns from the first request, or from the log, which variables are missing.
- The quickstart and `bun run e2e:offline` keep working without any secret.

**Non-Goals:**

- Judging how strong a secret is.

## Decisions

### 1. Seeding decides what counts as local

- **Decision**: Vercel and Cloudflare Workers are always hosted. A standalone server is local while it seeds the local defaults, because its operator's password is in the source too, so a secret would protect nothing. `SEED_LOCAL_DEFAULTS=0`, which the container sets and the guides ask for before a server goes on a network, makes it hosted.
- **Alternatives considered**:
  - `NODE_ENV=production`. Rejected: Workers bindings don't have it, and nothing else here depends on it.
  - The bind address. Rejected: a tunnel publishes a server that listens on localhost.

### 2. Refuse instead of warning

- **Decision**: A Control Plane with a missing secret serves nothing, not even `/health`. A warning in the log of a server that otherwise works is easy to miss.
- **Alternatives considered**: Refusing only `/internal/*`. Rejected: provider credentials would still be stored under a key from the source.

### 3. Name the variables in the response

- **Decision**: The `500` names the missing variables. On the serverless hosts the response is the first thing an operator sees, and it tells a stranger nothing they could use, because no route works.

### 4. The app gets its secrets from the entrypoint

- **Decision**: One module reads the secrets, with one function for hosted and one for local use. `createAuth` and `createControlPlaneApp` take them as required values. The check runs before the database is opened.

## Risks / Trade-offs

- **[Risk] A hosted Control Plane without these secrets stops after the update** → **Mitigation**: That is the purpose, and the message names what to set. The guide says what else to do: revoke the credentials that could be read, and register the providers again.
- **[Risk] Setting `BETTER_AUTH_SECRET` for the first time changes the key of the stored credentials when `PROVIDER_CREDENTIALS_KEY` is unset** → **Mitigation**: The guide says so. Those credentials have to be replaced anyway.

## Migration Plan

1. Set `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET` on the Control Plane, and the same `INTERNAL_CONTROL_SECRET` on the Gateway.
2. Deploy both. If a secret was missing before, follow the note in `docs/cloud-deployment.md`.

There is no schema change.
