# Tasks

## 1. Worker

- [x] 1.1 Listen for a stop request in `crates/node-agent/src/main.rs` before the engine starts, give up the start when one arrives, and use the same listener for the heartbeat loop and for the tunnel in `crates/node-agent/src/tunnel.rs`. Add a test that stops the real worker while its engine is loading, verifying `bun run check` passes
- [x] 1.2 Do the same for standby workers in `crates/node-agent/src/tunnel.rs`: one listener across reconnects, which also interrupts connecting and loading. Add a standby case to the test, verifying `bun run check` passes

## 2. Local reconciler

- [x] 2.1 Make `crates/local-reconciler/src/main.rs` ask workers to stop and wait for them, kill a worker together with its engine when time is up, and stop all workers before it exits. Add tests for a terminated instance, for quitting, and for a worker that does not react. Update `docs/local-development.md` and `docs/api-reference.md`, verifying `bun run check` passes

## 3. End-to-end test

- [x] 3.1 Make `scripts/e2e-offline.ts` check after every idle unload that no engine of an emulated EC2 worker is left, and wait for its processes to exit when it cleans up, verifying `bun run e2e:offline` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `fix-leftover-engines-after-worker-stop` once all task commits are reviewed and verified.
