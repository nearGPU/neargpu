# Proposal

## Why

Anyone who can reach a hosted Control Plane can sign up, and every account is an operator: it can register, change and delete providers, models, adapters, deployments and jobs, and its session token alone is enough to use every model through the Gateway. So a stranger can break the catalog and spend the owner's GPU money. Two smaller gaps belong to the same boundary: an operator can put a key or a provider into an organization they don't belong to, and the benchmark runner creates an account whose password can be worked out from the run ID that it prints in `scorecard.md`.

## What Changes

- **Sign-up closes behind the first account (`apps/control-plane`)**: `POST /api/auth/sign-up/email` creates the first account and answers `403` with the code `SIGN_UP_CLOSED` from then on, on the Bun, Vercel and Cloudflare Workers entrypoints. `ALLOW_SIGN_UP=1` opens it for teammates. A server that seeds the local defaults keeps it open, because its operator password is in the source anyway.
- **Organization membership (`apps/control-plane`)**: `POST /api/v1/keys` and `POST /api/v1/providers` accept an `organizationId` only from a member of that organization. Any other id, existing or not, gets the same `400`.
- **Tools that sign up (`packages/bench`, `packages/cli`)**: the benchmark runner gives its account a random password, and says how to pass an existing key when the Control Plane creates no new accounts. `ngpu login --name` shows why the sign-in failed when the sign-up that follows it is refused as well.
- **BREAKING** for hosted Control Planes: a second account needs `ALLOW_SIGN_UP=1`, and `bun run bench` against one needs `--api-key`.
- **Non-Goals**:
  - Roles. Every account keeps the same rights.
  - Invitations by email, which would need a mail service.
  - Access to the catalog lists. `GET /api/v1/*` keeps answering without a session.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `control-plane`: Who can create an account, and which organization a key or provider can join.
- `agentic-benchmarking`: How a run gets its key when the Control Plane creates no new accounts.
- `operator-cli`: What `ngpu login` reports when both sign-in and sign-up are refused.

## Impact

- **Control Plane (`apps/control-plane`)**: `src/auth.ts`, `src/server.ts`, `src/worker.ts`, `src/app.ts` and a new `src/accounts.test.ts`. No schema change.
- **Tools**: `packages/bench/src/scorecard.ts` and `packages/cli/src/cli.ts` with their tests.
- **Documentation**: `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/local-development.md`, `docs/benchmarks.md` and `AGENTS.md`.
