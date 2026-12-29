# Proposal

## Why

The first run of a `gang://` model on two real Macs worked only with a workaround. Five things go wrong:

1. **The gang does not start when one Mac is slow.** The worker gives Python three seconds to import MLX. A Mac that needs longer counts as one without `mlx_lm`, and the worker starts a stand-in that cannot load a model folder.
2. **A failed start takes minutes and blames the wrong Mac.** The Gateway waits for every member before it reports anything, and a worker does not hear a stop request while it starts an engine. So when one Mac fails, the client learns minutes later that the other one timed out.
3. **Every Mac loads the whole model before it keeps its share.** A gang exists for models that are too big for one Mac, and exactly those do not fit while they load.
4. **A crash goes unnoticed.** Nobody watches an engine once it is ready. After a crash every request fails or hangs, and the gang recovers only when no request arrives for the whole idle timeout.
5. **Rank `0` opens a port to the whole network.** The followers fetch their work there, without a password.

The built-in MLX driver also ignores tools and sampling settings, so coding agents cannot use a gang at all.

## What Changes

- Run MLX model folders on the HTTP server that comes with `mlx-lm`, and remove the built-in driver. The server loads only the rank's share of the weights, passes requests on over MLX's own connection between the ranks, and handles tools, sampling settings, several requests at once and reuse of earlier prompts. A small starter script in the worker adds what a gang needs on top.
- Report a missing or outdated `mlx-lm` instead of starting the stand-in, without a time limit that a slow Mac can miss.
- Put the engine's own error message into the failure that the client sees.
- Let a worker give up a start at any moment. A download that is under way goes on, so the next start finds the weights.
- Report a failed gang start right after the first failure, and name the members that failed and those that were still starting.
- Tell the Gateway when an engine stops by itself. The Gateway takes the worker out of rotation, stops the other ranks, and starts afresh with the next request. This helps single standby machines too.
- End a streamed reply that breaks with an error instead of cutting it off as if it were complete.

**Non-goals**: starting all ranks at the same moment after the last download, noticing a pulled cable or a Mac that falls asleep, `/v1/messages` for MLX folders, a limit for the prompt cache, and cloud workers that use the tunnel.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `worker-runtime`: Run MLX folders on `mlx-lm`'s server, report why an engine failed, give up a start on request, and report an engine that stopped by itself.
- `inference-gateway`: Report gang start failures promptly and with the right member, recover from an engine that stopped, and mark broken replies.

## Impact

- **Worker**: `crates/node-agent/src/engine.rs`, the new `crates/node-agent/src/mlx_lm_launcher.py`, `tunnel.rs`, `main.rs` and `s3_sync.rs`.
- **Protocol**: a new frame `engineExited` from worker to Gateway. A Gateway that does not know it ignores it.
- **Gateway**: `crates/gateway/src/tunnel.rs`, `coordinator.rs` and `proxy.rs`.
- **Operators**: every Mac that runs MLX folders needs `mlx-lm` 0.32 or later. `MLX_DISTRIBUTED_BIN` works as before.
- **Docs**: `docs/local-development.md`, `docs/api-reference.md`, `docs/developer-guide.md`, `docs/cloud-deployment.md` and `AGENTS.md`.
