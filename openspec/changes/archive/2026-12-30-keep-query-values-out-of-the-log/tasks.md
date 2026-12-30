# Tasks

## 1. Failed queries in the log

- [x] 1.1 Patch drizzle-orm 0.45.2 so that its error holds no values (`patches/`, `package.json`, `bun.lock`), copy the patch into `infra/containers/control-plane.Dockerfile`, and add tests in `packages/db/src/query-error.test.ts` and `apps/control-plane/src/log.test.ts`, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `keep-query-values-out-of-the-log` once all atomic task commits are reviewed and verified.
