# Proposal

## Why

When a query fails, the error of drizzle-orm 0.45 holds the statement with all of its values, and Postgres repeats a refused row in the error's `detail`. The Control Plane and its libraries write that error to the log. A log is read by more people and kept in more places than the database it comes from.

## What Changes

- **A failed query is logged without its values (`packages/db`, `patches/`)**: the log shows the statement with its placeholders, and the reason, code and constraint that the database gave. A patch of drizzle-orm leaves the values out of the error, as drizzle-orm 1.0 does by itself. What Postgres repeats in `detail` and `where` can still be read by code, but isn't printed.
- **The container image installs with the patch (`infra/containers/control-plane.Dockerfile`)**.
- **Non-Goals**:
  - Postgres's own sentence, which can quote a single value of the wrong type, such as `invalid input syntax for type integer`.
  - Changing which errors are logged, or what a client gets to see.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `control-plane`: What the log holds of a failed query.

## Impact

- **Dependencies**: `patches/drizzle-orm@0.45.2.patch` and its entry in `package.json` and `bun.lock`. No version changes.
- **Tests**: `packages/db/src/query-error.test.ts` for each database driver, and `apps/control-plane/src/log.test.ts` for the whole Control Plane.
- **Container image**: one more `COPY` in `infra/containers/control-plane.Dockerfile`.
