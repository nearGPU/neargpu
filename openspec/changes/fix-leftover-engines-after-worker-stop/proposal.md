# Proposal

## Why

When an emulated EC2 instance goes away, the local reconciler kills its worker outright. Only the worker knows which engine it started, so `llama-server` keeps running with the model in memory, and nothing ever stops it. One run of `bun run e2e:offline` left five engines behind that held about 28 GiB. The test passed anyway, because it only asks the Gateway which workers it knows.

Stopping the reconciler has the same effect. `SIGTERM` ends it at once, and its workers and their engines keep running.

Workers have a gap of their own: they do not listen for a stop request while they load a model.

- A worker on an emulated instance exits at once and leaves the loading engine behind.
- A standby worker (`ngpu node join`) usually ignores the request, finishes loading, and keeps running until it is asked again. If the model was requested right after the worker connected, it can also exit and leave the engine behind.

## What Changes

- The reconciler asks a worker to stop with `SIGTERM` and waits while it unloads its engine. If the worker is still there after `ENGINE_STOP_GRACE_SEC` plus five seconds, the reconciler kills the worker and its engine.
- The reconciler stops its workers the same way before it exits, whether it was asked to quit or ran into an error.
- Every worker listens for a stop request from before it starts an engine until it exits. A request during a cold start ends the engine and the worker.
- The end-to-end test fails when an engine outlives its emulated instance.

**Non-goals**: cleaning up after a reconciler or worker that was itself killed with `SIGKILL`.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `worker-runtime`: Require that the engine stops together with its emulated instance, with the reconciler, and with a worker that is still loading.

## Impact

- **Local reconciler (`crates/local-reconciler/src/main.rs`)**: how it stops workers, and what it does on `SIGINT` and `SIGTERM`.
- **Worker (`crates/node-agent/src/main.rs`, `crates/node-agent/src/tunnel.rs`)**: when it listens for a stop request, on emulated instances, in cloud containers and in standby mode. No protocol, database or API change.
- **Tests and docs**: `scripts/e2e-offline.ts`, new tests in both crates, `docs/local-development.md`, and `docs/api-reference.md`.
