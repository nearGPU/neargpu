# Tasks

## 1. Secrets of the Control Plane

- [x] 1.1 Require secrets of its own on a hosted Control Plane in `apps/control-plane` (`src/secrets.ts`, `src/index.ts`, `src/worker.ts`, `src/server.ts`, `src/auth.ts`, `src/app.ts`), add tests for all hosting entrypoints in `src/secrets.test.ts`, and document it in `docs/cloud-deployment.md`, `docs/api-reference.md`, `docs/local-development.md` and `AGENTS.md`, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `refuse-hosting-without-secrets` once all atomic task commits are reviewed and verified.
