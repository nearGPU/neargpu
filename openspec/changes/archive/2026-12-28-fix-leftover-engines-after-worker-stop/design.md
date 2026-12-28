# Design

## Context

See `proposal.md` for the failures. The engine is a child of the worker, and the worker is a child of the reconciler. A process that is killed leaves its children running, and macOS offers no way to end them together.

The worker already unloads its engine when it gets `SIGTERM`: it asks the engine to exit and kills it after `ENGINE_STOP_GRACE_SEC`. What was missing is a reconciler that asks, and a worker that listens in time.

## Goals / Non-Goals

**Goals:**

- No engine outlives its worker in any of the ways a worker normally stops: idle unload, quitting the reconciler or the worker, and giving up on a cold start.
- One request is enough to stop a worker, whatever it is doing.
- The unit tests fail without the fix, and need neither Docker nor a model.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Ask first, kill when time is up

The reconciler waits for as long as the worker may wait for its engine (`ENGINE_STOP_GRACE_SEC`, which the worker inherits from it), plus five seconds. That way it never cuts off a worker that is still unloading.

When time is up it kills the worker's children first and then the worker. The other way round, nothing would connect the engine to its worker any more.

_Alternative:_ start each worker in its own process group and kill the group. That would also catch the engine of a crashed worker. Rejected because `Ctrl-C` and a closed terminal would no longer reach the workers, so a reconciler that dies without cleaning up would leave more behind than it does today.

### 2. Stop workers in the background

A worker stops next to the main loop, so an engine that is slow to exit does not hold up the next cold start. Before it exits, the reconciler stops all workers at the same time and waits for them.

### 3. One listener for the worker's whole life

A worker creates its stop listener before it starts an engine and uses it until it exits. When a request arrives during a cold start, the worker drops the attempt, and that also kills the engine process it had launched.

Before, the worker created a new listener every time it went back to waiting, and a request that arrived in between was lost. For a standby worker "in between" includes the whole time it takes to download and load a model.

### 4. Recognize engines by the cache folder

The end-to-end test gives the reconciler the full path of the worker cache. The path shows up in the arguments of every engine those workers start, so the test finds exactly these engines and ignores all others on the machine. It first checks that it can see the engine of a warm worker, so that the check cannot pass by looking for the wrong thing.

## Risks / Trade-offs

- **A reconciler or worker that is killed with `SIGKILL` still leaves engines behind.** Unchanged, and out of scope here.
- **The old and the new engine can overlap for a moment** when a request arrives while a worker is still unloading. Before, the old engine stayed for good.
