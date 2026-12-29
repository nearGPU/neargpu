# Tasks

## 1. Worker

- [x] 1.1 Run MLX model folders on `mlx-lm`'s server through `crates/node-agent/src/mlx_lm_launcher.py`, remove the built-in driver and its coordination port, report a missing or outdated `mlx-lm`, count a rank as ready once the model is loaded, and put the engine's last error into the failure. Test the starter as two ranks on small stand-ins for MLX. Update `docs/local-development.md`, `docs/api-reference.md`, `docs/developer-guide.md`, `docs/cloud-deployment.md` and `AGENTS.md`, verifying `bun run check` passes
- [x] 1.2 Let a standby worker give up a start on `StopEngine`, on another `SpawnEngine` and on shutdown, while a download goes on in the background and the next start waits for it, verifying `bun run check` passes

## 2. Gateway

- [ ] 2.1 Report a failed gang start right after the first failure with all members that failed or were still starting, and stop the engine of a single node whose start timed out, verifying `bun run check` passes
- [ ] 2.2 Send `engineExited` from standby workers when an engine stops by itself, and retire the worker in the Gateway so that the next request starts a fresh one, also while a gang is starting, verifying `bun run check` passes
- [ ] 2.3 End streamed replies that break or stop without an end marker with an error event, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `fix-mac-gang-start-and-recovery` once all task commits are reviewed and verified.
