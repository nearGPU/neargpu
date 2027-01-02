# Agent guide for nearGPU

This file is for coding agents working in this repository. It covers what the guides in `docs/` assume you already know, and the things earlier sessions only learned by hitting them. Read it before you build, run, or change anything; follow the links for full procedures.

## What this repository is

nearGPU serves open-weights models over OpenAI-style (`/v1/chat/completions`) and Anthropic-style (`/v1/messages`) HTTP endpoints, and keeps GPU memory at zero while idle. A request wakes a worker, the worker loads the model, and an idle timeout unloads it again.

| Piece               | Code                             | Role                                                                                 |
| :------------------ | :------------------------------- | :----------------------------------------------------------------------------------- |
| Control Plane       | `apps/control-plane` (Bun)       | Accounts, API keys, and the catalog of providers, models and deployments. Port 3001. |
| Gateway             | `crates/gateway` (Rust)          | Client traffic on port 8080, worker tunnels, scaling and idle reaping.               |
| Node agent (worker) | `crates/node-agent` (Rust)       | Downloads weights from S3, runs `llama-server`, and connects out to the Gateway.     |
| Local reconciler    | `crates/local-reconciler` (Rust) | Turns emulated EC2 instances into local worker processes. Local development only.    |
| Operator CLI        | `packages/cli` (`bun run ngpu`)  | Login, providers, models, deployments, keys, `node join`, `fleet`, `usage`.          |
| AWS emulator        | `infra/aws-emulator` (Docker)    | Local S3 and EC2 on port 9297. The only piece that needs Docker.                     |

The worker loads weights only from S3-compatible storage. There is no way to point it at a local file, so every local setup needs the emulator or a real bucket.

## Toolchain

- **Bun is pinned in `mise.toml`.** If `bun --version` is older than the pin, run commands as `mise exec -- bun ...`.
- **Rust is pinned in `rust-toolchain.toml`.** rustup installs it on the first `cargo` command.
- **Installs and builds go through `sfw`** (`sfw bun install`, `sfw cargo build`). It vets every dependency download, and `bunfig.toml` refuses packages published in the last seven days. Keep both in place; do not work around a blocked package without asking.
- **If `sfw cargo` fails with a certificate error for `index.crates.io`,** run `sfw sh -c 'CARGO_HTTP_CAINFO="$SSL_CERT_FILE" exec cargo build ...'`. This keeps the checks on. Building with `--offline` is not a fallback, because the local crate cache can lag `Cargo.lock`.
- **`bun run check` is the gate before you call work done.** It runs the type check, format check, lint, `bun run test`, then `cargo fmt --check`, clippy with warnings as errors, `cargo test` and `cargo deny check`. `bun run format` also formats Markdown, so run it after editing docs.

## Conventions

- **Commits** use `type(scope): summary` with a body that says why, one concern per commit. Look at `git log` for the tone.
- **No proprietary product names** in code, comments, docs or commit messages (`openspec/config.yaml`). Naming cloud providers, open-source software and open-weights models is fine. This is also why commits here carry no tool attribution lines.
- **Behavior changes go through OpenSpec.** `openspec/specs/` holds the current requirements and `.agents/skills/openspec*` holds the workflow. Each task maps to one commit.
- **Every runtime feature must stay testable offline,** against the emulator and a local model. `bun run e2e:offline` is the end-to-end check; it expects debug binaries in `./target/debug` and the Qwen3 4B file from the quickstart.
- **When you add or rename a flag or environment variable,** update `docs/api-reference.md` in the same change.

## Running the stack

[`docs/local-development.md`](./docs/local-development.md) has the procedures. Section 4 is the emulated-EC2 layout, and section 8 is one Mac as Gateway and worker, including how to expose it to a LAN. Facts that are easy to get wrong:

- **Everything listens on localhost by default.** A second machine cannot join or send requests until you make the Gateway reachable: through an SSH forward, portless or Tailscale Serve, or as plain HTTP with `GATEWAY_PUBLIC_ADDR=0.0.0.0:8080`. Section 8 compares them. `fx` refuses plain HTTP to another machine.
- **Local seeding is not safe on a network.** Unless `SEED_LOCAL_DEFAULTS=0`, the Control Plane creates `operator@local.inference` with a password that is in the source and seeds `ngpu_sk_local_dev_harness_key_0001` on first boot. Dev-key seeding is idempotent by SHA-256 hash so revoking that key survives restarts without duplicate rows, but set `SEED_LOCAL_DEFAULTS=0` and revoke the dev key before binding to a network.
- **`ngpu login --sign-up` needs an email other than `operator@local.inference`,** because seeding already created that account.
- **Sign-up closes after the first account** unless the Control Plane seeds the local defaults or runs with `ALLOW_SIGN_UP=1`. Every account is an operator, so open it only while a teammate signs up.
- **Generate secrets once and reuse them.** `INTERNAL_CONTROL_SECRET` must match between Control Plane and Gateway, and `GATEWAY_CLUSTER_TOKEN` between Gateway, workers and the CLI. Section 8 keeps them in `.data/stack/env`; load that file before starting any process. With `SEED_LOCAL_DEFAULTS=0`, the Control Plane doesn't start without `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET`. The Gateway never starts without `GATEWAY_CLUSTER_TOKEN`.
- **Run workers from the repository root.** The node agent finds the emulator's CA and credentials under `.data/aws-emulator/9297/` by relative path.
- **Size `--vram-mb` from the machine, not from its installed memory.** `llama-server --list-devices` prints what the GPU can use. A standby node that omits the flag advertises 32768.
- **A pushed model is stored three times under `.data/`** (`models/`, `s3-overflow/`, `worker-cache/`). Check free disk before pushing a large one.
- **`.data/` is git-ignored and belongs to one checkout.** A second git worktree starts with no models, no database and no secrets. Only one Control Plane at a time can use the database in it; another one stops with `is in use`.
- **`--context-length` is one pool shared by all concurrent requests,** not a limit per request. Check `n_ctx_slot` in the worker log after a load, and size it for the largest prompt plus whatever runs alongside.
- **Registered models can be updated or deleted in place.** Use `ngpu models update <id>` (`--context-length`, `--spec-type`, repeatable `--extra-arg`, `--clear-spec`, `--clear-extra-args`) and `ngpu deployments delete <id>` / `ngpu models delete <id>`. Model updates apply on the next worker wake after idle unload.
- **Secondary Macs stream emulator overflow shards automatically.** Shards past 256 MiB in `.data/s3-overflow/` on the Gateway host are served over `GET /internal/s3-overflow/{bucket}/{shard_file}` (`x-cluster-token`), and directory `--file <dir>` pushes pack/unpack tar-backed manifests automatically.
- **A gang (`gang://`) splits MLX folders with `mlx-lm`'s own server,** so every Mac needs a Python (`MLX_PYTHON_BIN` / `python3`) with `mlx-lm` 0.32 or later, unless `MLX_DISTRIBUTED_BIN` names another runner. The worker starts the server through `crates/node-agent/src/mlx_lm_launcher.py`, the only Python program in this repository; its comments say what it changes and why. Single-file weights are not split: Rank `0` refuses them when the model's `--vram-mb` exceeds its own `--vram-mb` (unless `MLX_ALLOW_UNSHARDED_FALLBACK=1`).
- **The Gateway enforces `UPSTREAM_HEADER_TIMEOUT_SEC` (default 600s) for headers and per-chunk `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC` (default 300s of silence)** (`crates/gateway/src/{proxy,tunnel}.rs`). Streamed replies continue past five minutes while chunks keep arriving and emit `CancelHttpRequest` on client disconnect, whereas non-streaming requests only emit headers once the whole reply is ready, so test long prompts with `"stream": true`. Opt-in `--engine splash` (`SPLASH_BIN`) is also supported on single-Mac standby workers. It needs its draft model as a folder of `.safetensors` weights, not a `.gguf` file, and it exits on `llama-server` flags left in `--extra-arg`.
- **Speculative decoding** supports the n-gram modes, `draft-simple`, `draft-eagle3`, and `draft-dflash2` with optional `--spec-draft-sampling greedy|probabilistic` (`SpeculativeDecodingMode` in `crates/protocol/src/lib.rs`). Pass any other `llama-server` flags via repeatable `--extra-arg`.

## Ask the user before you do these

These change what other people or other machines can reach, cost money, or are slow to undo, so confirm first unless the user already asked for exactly that:

- Binding the Gateway or Control Plane to a network address, publishing it with portless or Tailscale, or turning on a sharing service such as Remote Login.
- Registering a cloud provider or creating a deployment that can start paid GPUs.
- Starting the release workflow without a dry run or with `trial_image`, or approving its deployment. A version on crates.io can't be taken back.
- Uploading weights to a real S3 or R2 bucket.
- Revoking keys or deleting accounts, models, or anything under `.data/`.
- Downloading multi-gigabyte model files.
- Starting Docker, which also restarts whatever other containers the user has set to restart.

When you stop a process, stop the one you started: look up the process id for its port (`lsof -nP -iTCP:3001 -sTCP:LISTEN -t`) or use a pid file. A name pattern such as `pkill -f "bun src/server.ts"` also matches the user's running stack.

## Checking that it works

```bash
curl http://127.0.0.1:3001/health          # Control Plane
curl http://127.0.0.1:8080/health          # Gateway
bun run ngpu fleet                         # standby nodes and warm workers
bun run ngpu usage --model <model-id>      # tokens, cached %, TTFT, tok/s (--engine, --provider); needs a login
bun run bench --suite session-replay       # 1,2,4-stream multi-turn cache & tok/s replay
llama-server --list-devices                # GPU memory the worker can use
```

A deployment works when a streamed `/v1/chat/completions` request returns tokens and `bun run ngpu usage --model <model-id> --limit 1` then shows the token counts of that request. `usage` needs a login, as every command that reads the catalog does: if `ngpu` asks for one, run `bun run ngpu login` or have the user run it. Without `--limit`, `usage` adds up only the newest 50 requests. Do not look for a streamed request in the Gateway log: it has a `completed non-streaming inference request` line only for replies that are not streamed. Report what you ran and what came back; if you could not test something, say so.
