# Tasks

## 1. Accounts and Organizations on the Control Plane

- [ ] 1.1 Close sign-up after the first account in `apps/control-plane` (`src/auth.ts`, `src/server.ts`, `src/worker.ts`) with `ALLOW_SIGN_UP=1` to open it, add tests for all hosting entrypoints in `src/accounts.test.ts`, and document it in `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/local-development.md` and `AGENTS.md`, verifying `bun run check` passes
- [ ] 1.2 Accept `organizationId` on `POST /api/v1/keys` and `POST /api/v1/providers` only from a member of that organization in `apps/control-plane/src/app.ts`, add tests in `src/accounts.test.ts`, and document it in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Tools That Sign Up

- [ ] 2.1 Give the benchmark runner's account a random password and name `--api-key` when sign-up is closed in `packages/bench/src/scorecard.ts`, report both refusals of `ngpu login --name` in `packages/cli/src/cli.ts`, add tests in both packages, and update the hosted example in `docs/benchmarks.md`, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `close-sign-up-after-first-account` once all atomic task commits are reviewed and verified.
