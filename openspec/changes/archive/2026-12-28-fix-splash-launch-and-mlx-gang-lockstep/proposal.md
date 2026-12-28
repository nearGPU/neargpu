# Proposal

## Why

Running the two newest Apple Silicon paths on real hardware showed that neither survives normal use:

1. **Splash never starts.** The worker passes the weights path as `--model`, but Splash accepts only an `OWNER/REPO` name there and exits with a usage error. Local files belong in `--model-dir`. Three smaller mistakes sit behind the first one:
   - Splash ignores `SPLASH_CACHE_DIR`, so the persistent cache would land in the user's home folder instead of the worker's `0700` folder. Splash takes the location from `--cache-dir`.
   - `XDG_CACHE_HOME` moves the Hugging Face cache, so Splash cannot find a draft model the operator already downloaded.
   - Splash needs a draft model as a folder of `safetensors` weights and refuses a single `.gguf` file.
2. **A split MLX model stops answering after five quiet seconds.** The follower keeps its five-second connect timeout for the whole session, so it exits when no request arrives in that time. The next request then waits for a rank that is gone.
3. **A split MLX model answers with garbage after one client disconnects.** Rank `0` stops generating when its write fails, while the follower carries on with the abandoned reply. Every later request pairs its collectives with that leftover work.

The tests did not catch any of this because the Splash stand-ins accept every argument and the built-in MLX driver has no multi-rank test.

## What Changes

- Start Splash with `--model local/<label> --model-dir <weights path>`, the catalog model ID as its served and announced name, and `--cache-dir` for the worker's `0700` cache folder. Stop setting `SPLASH_CACHE_DIR` and `XDG_CACHE_HOME`.
- Refuse a draft model that is a single file with an error that says what to upload instead.
- Make `--no-persistent-cache` in `extraArgs` work. The worker already recognized it, but passed it on to Splash, which does not have that flag.
- Clear the follower's socket timeout once it is connected.
- Make all MLX ranks stop on the same token, whether a reply ends normally, the client leaves, or sending a chunk fails.
- Make the Splash stand-ins refuse what Splash refuses, and run the MLX driver as two ranks in the unit tests.

**Non-goals**: passing `tools` or sampling settings through the built-in MLX driver, splitting model types that `mlx_lm` cannot shard, noticing a follower that crashed, and making Splash the default engine.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `worker-runtime`: Correct the `splash serve` launch contract, and require MLX gang ranks to survive idle gaps and client disconnects.

## Impact

- **Worker (`crates/node-agent/src/engine.rs`)**: `build_splash_serve_args`, `SplashBackend`, and the embedded MLX driver. No protocol, database or API change.
- **Existing Splash models**: `--engine splash` never started before, so no working setup changes. A model with a `.gguf` draft now fails with an explanation.
- **Tests and docs**: `scripts/e2e-offline.ts`, `docs/local-development.md`, `docs/api-reference.md`, and `AGENTS.md`.
