# Design

## Context

See `proposal.md` for the three failures. These facts, checked against Splash 1.9.1 and MLX 0.33 with `mlx-lm` 0.32, shape the fixes:

- `splash serve --model-dir PATH` takes a GGUF file or an MLX folder and never contacts the Hub. `--model` stays required but is only a label then. It must look like `OWNER/REPO`, without `--`, `..`, or a `.git` ending, and the repository part can have at most 96 characters.
- Splash resolves relative paths against the directory it was started in.
- Splash needs a draft model for every model it serves. Without `--draft-model` it uses the one published for that model family if the Hugging Face cache already holds it, and otherwise exits with a message that names the file to download.
- `mlx_lm.stream_generate` starts computing token `n + 1` before it hands out token `n`. If every rank stops after the same token, every rank has started the same work.

## Goals / Non-Goals

**Goals:**

- Splash starts from any catalog model whose files it supports, and reports the catalog ID to clients.
- No request can break the gang for the next request.
- The unit tests fail when any of these fixes is taken out, without needing Splash, MLX or a GPU.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Build the Splash label from the model ID

Catalog IDs can hold any characters, so the label is `local/` plus the ID with everything except ASCII letters and digits replaced by `_`, cut to 96 characters. That always passes Splash's check. Clients never need it, because `--served-model-name` and `--announce-served-name` carry the real ID.

_Alternative:_ a fixed label such as `local/model`. Rejected because Splash prints the label in its log, where the model's name is useful.

### 2. Check the draft before starting Splash

`SplashBackend::start` looks at the synced draft and refuses a file. Splash refuses it too, but its usage error appears only in the worker's log and does not say how to upload a folder. A missing draft is left to Splash, because only Splash knows whether the Hugging Face cache already holds one.

### 3. Agree on a stop flag with every token

Each rank adds its own flag (`1` for "stop") to an `all_sum` with every token and leaves the loop when the sum is above zero. Only Rank `0` ever raises it: when the client's socket is closed or handling a token raised an error. An error is raised again only after the loop has ended on all ranks.

Ranks act on the flag of the previous token, not the current one. That sum has already been computed by the time the token arrives, so checking it does not hold up the token that is being computed. The cost is one extra token after a client leaves.

Rank `0` sends the response headers before it announces the request to the followers. That way nothing can fail between the announcement and the loop.

_Alternatives:_

- _Finish the abandoned reply without sending it._ Simple, but the gang stays busy for up to `max_tokens` tokens.
- _Send a "stop" line over the coordination socket._ The follower would read it at an unknown token, so the ranks could still stop at different ones.

### 4. Stand-ins that refuse what the real programs refuse

The Splash stand-ins in the unit test and in `scripts/e2e-offline.ts` know Splash's flags, check the shape of `--model`, and require `--model-dir` to exist. For the driver, the unit test runs the real driver code as two processes on top of small `mlx.core` and `mlx_lm` replacements. Their collectives carry a label, so two ranks that are out of step produce visible garbage, as they do on real hardware.

## Risks / Trade-offs

- **The stand-ins' flag list can fall behind Splash.** It only needs the flags nearGPU sends, and a real Splash remains the final check.
- **The stop flag adds one small collective per token.** Its cost is measured with two local ranks before the task is closed.
- **A rank that crashes still blocks the others.** Unchanged, and out of scope here.
