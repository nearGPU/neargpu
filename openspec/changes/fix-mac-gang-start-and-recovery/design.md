# Design

## Context

See `proposal.md` for the five failures. These facts, checked with MLX 0.33 and `mlx-lm` 0.32.2, shape the fixes:

- `mlx_lm.server` splits a model across ranks since 0.30.7. Rank `0` serves HTTP and shares every request with the others over MLX's own connection. Each rank reads only its share of the weights.
- It answers requests for exactly the name it was started with, and takes that name as a path. For any other name it tries to download a model.
- `/health` answers as soon as the HTTP server runs, before the model is loaded. When generation fails, the process stays and answers every request with an error.
- It notices that a client has left only when it sends something, so a reply that is not streamed runs to its end. Replies that it computes in a batch stop on all ranks. Replies that it computes one at a time, such as those with a `seed`, stop only on Rank `0`, and the gang never answers again.
- It speaks HTTP/1.0. A streamed reply ends when the connection closes, so a crash looks like the normal end.
- Ranks listen for each other only on their own `peerAddr`, and only until they are connected. The last rank tries to reach Rank `0` after 0, 1, 3, 7 and 15 seconds, and fails after 31.
- When one rank dies, Rank `0` notices after about five seconds. A follower does not notice that Rank `0` is gone.

## Goals / Non-Goals

**Goals:**

- A gang starts on slow Macs, and with models that fit only when they are split.
- Every failure reaches the client within seconds, with the reason and the right member.
- After any crash the next request gets a fresh engine.
- The unit tests fail when any of these fixes is taken out, without needing MLX or a GPU.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Use `mlx-lm`'s server instead of our own driver

It already does what the driver lacked: loading only a share, tools, sampling settings, batches and prompt reuse. The coordination port disappears with the driver.

_Alternative:_ repair the driver. Rejected because it would mean writing and maintaining a second model server.

### 2. Add what is missing in a starter script

`mlx_lm_launcher.py` is part of the worker binary. The worker writes it to its cache folder and runs it with the Mac's Python. It changes the server in five places:

- It exits when generation fails, so the worker needs to watch only the process.
- It writes a file once the model is loaded, which happens on all ranks at the same time.
- It checks with every token whether the client is still connected.
- It makes the ranks agree on stopping a reply that is computed alone. They add up a stop flag with every token and act on the previous token's sum, as the old driver did. This part is skipped once `mlx-lm` handles the case itself.
- It turns off downloads, so that a request cannot make a worker fetch another model.

The model name is solved without touching the server: the worker creates a link named after the model ID and starts the server next to it.

### 3. Check `mlx-lm` without a time limit

The script reads the installed version from the package's metadata, which does not import MLX. When `mlx-lm` is missing or older than 0.32, it exits with a message that names the Python interpreter. A slow Mac just takes longer, up to `ENGINE_READY_TIMEOUT_SEC`.

The ranks connect before the script imports `mlx_lm`, because that import takes most of the time on a slow Mac and MLX tries to connect for only 15 seconds.

A model folder never falls back to the stand-in, which runs `llama-server` on Rank `0` and cannot read a folder. Single-file weights keep it, together with its memory check.

### 4. Take the reason from the engine's last words

The worker passes the server's stderr on to its own and keeps the last line. When the process exits or aborts, that line becomes part of the failure message, because Python and C++ write an error last. When any other signal ends the process, the line is not the reason, so the message leaves it out.

### 5. Start an engine next to the session, not inside it

The standby session polls the start together with its socket. `StopEngine`, another `SpawnEngine`, a lost connection or a shutdown drop the start, and that kills an engine process that is already running.

Weights are fetched in a task of their own that goes on when the start is dropped. Otherwise a model that takes longer to download than the Gateway waits would start from zero every time. One lock per file keeps the next start from writing into the same download. It waits, and then finds the file complete.

### 6. Report the first failure, and collect for a moment

The Gateway reacts to the first member that fails. The failure of one rank can break the others within milliseconds, so it listens for half a second longer and reports all failures in the order they arrived. After a timeout it names the members that were not ready. Then it stops all members, so that a retry finds them free.

A start on a single standby node that timed out now ends with `StopEngine` too. Before, the engine finished loading and kept its memory without anyone using it.

### 7. One way to retire a worker that stopped

A worker that sees an engine process exit sends `engineExited` with the reason. The Gateway then, in this order:

1. removes the worker's member list, so that only the first report counts and a start that is just finishing sees it
2. takes the worker out of rotation
3. stops the engines on all members
4. fails the replies that are still open, with the reason

Clients that retry after step 4 find free nodes. This runs in its own task, because the answers to step 3 arrive through the session that reported the exit. A lost tunnel connection takes the same path.

When the engine that writes a reply crashes, its connections close a moment before the process has ended. The client would get an error without a reason, or what looks like a normal end over HTTP/1.0. So when a reply fails or ends by a closed connection, the worker asks for the engine's health page. If it gets no answer, it keeps the reply open for step 4, for at most ten seconds. Whether the engine accepts a connection is not enough to go by, because a dying process does so for some microseconds longer.

### 8. Recognize an incomplete reply by its missing end

A streamed reply is complete when it had a `finish_reason`, `[DONE]`, `message_stop` or an error event. When the upstream stream fails, or ends without any of these, the Gateway adds an error event in the format of the endpoint and no `[DONE]`.

A request that wakes an engine has its `200 OK` before the engine sees it. If the engine then answers with an error, the Gateway turns that into the same kind of event. Before, the JSON body went into the event stream as it was, and clients ignored it.

_Alternative:_ let the worker decide. Rejected because it knows whether the engine is still there, but not whether a reply was complete, and because cloud workers can serve the Gateway without a tunnel.

## Risks / Trade-offs

- **The starter relies on internals of `mlx-lm`.** The names it needs exist in all versions from 0.30.7 to the current development version. If one disappears, the start fails with a message that names it.
- **MLX's connection between the ranks has no password.** It is open for a moment during the start, and `mlx-lm` trusts what it receives there. The docs ask for a direct cable or a trusted network.
- **`--context-length` does not limit prompts here,** because `mlx-lm`'s server has no such limit. It sets the longest reply for requests that name none.
- **The prompt cache keeps up to ten conversations of any size.** `--prompt-cache-bytes` limits it, and the docs say so.
- **A follower keeps one CPU core busy while the model is loaded,** because MLX waits for the other rank that way.
- **Ranks that finish downloading at very different times can still miss each other.** The start then fails with a clear message, and the next request finds the weights in place.
