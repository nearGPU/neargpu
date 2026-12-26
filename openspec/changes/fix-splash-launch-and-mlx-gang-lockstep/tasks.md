# Tasks

## 1. Splash launch

- [x] 1.1 Start Splash with `--model-dir`, a valid `--model` label, `--served-model-name`, `--announce-served-name` and `--cache-dir` in `crates/node-agent/src/engine.rs`, stop setting `SPLASH_CACHE_DIR` and `XDG_CACHE_HOME`, refuse a single-file draft model, and keep `--no-persistent-cache` from reaching Splash. Make the stand-ins in the unit test and in `scripts/e2e-offline.ts` refuse unknown flags and a path as `--model`. Update `docs/local-development.md`, `docs/api-reference.md` and `AGENTS.md`, verifying `bun run check` passes

## 2. MLX gang

- [ ] 2.1 Clear the follower's socket timeout after it connects in the built-in MLX driver, and add a unit test that runs the driver as two ranks through an idle gap, verifying `bun run check` passes
- [ ] 2.2 Make all ranks stop on the same token when a client leaves or a write fails, skip requests whose client left while queued, and add unit tests for a streamed and a non-streamed disconnect, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `fix-splash-launch-and-mlx-gang-lockstep` once all task commits are reviewed and verified.
