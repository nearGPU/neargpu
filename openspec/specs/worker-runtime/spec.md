# worker-runtime Specification

## Purpose
Executes inside ephemeral or local GPU worker environments as a static Rust sidecar that streams sharded model weights from S3-compatible storage, manages native inference engines (`llama-server` and `mistral.rs`), registers outbound with the gateway, and reconciles emulated EC2 state locally.

## Requirements

### Requirement: Concurrent Sharded S3 Weight Synchronization
The worker node agent SHALL support seeding and pulling multi-gigabyte `.gguf` and `.safetensors` artifacts across S3-compatible stores using concurrent 16 MiB shards and a JSON manifest, caching verified weights locally, and spilling overflow shards cleanly when targeting `aws/aws-emulator`'s 1 GiB in-memory S3 cap.

#### Scenario: Cold worker pulls sharded weights and warm worker hits cache
- **WHEN** `ensure_weights_from_s3` runs against an S3 manifest URI for the first time and then runs a second time for the same URI
- **THEN** the first run SHALL reassemble all shards concurrently into the local worker cache matching `total_bytes`, and the second run SHALL verify the cached file length against the S3 manifest without re-downloading shards

### Requirement: Native Inference Engine Lifecycle
The worker node agent SHALL launch and health-check native compiled inference servers (`llama-server` with `--jinja` and `--cache-reuse`, or `mistralrs`) on an ephemeral localhost port, register outbound with the gateway using its one-time `join_token`, and terminate the child engine process cleanly on shutdown, including a shutdown that is requested while the engine is still starting.

#### Scenario: Worker boots llama-server and registers ready
- **WHEN** `node-agent` starts with a valid `WORKER_BOOTSTRAP_JSON` specifying `engine: "llama-server"`
- **THEN** it SHALL wait for `GET /health` to return HTTP 200 before posting `NodeRegistrationRequest` to `/internal/nodes/register`

#### Scenario: Stopping a worker while its engine is loading
- **WHEN** `node-agent`, started with a bootstrap payload or in `standby` mode, receives `SIGINT` or `SIGTERM` after it has launched the engine and before the engine answers its health check
- **THEN** it SHALL end the engine process and exit, without reporting the engine as ready to the gateway and without needing a second signal

### Requirement: Local Emulated EC2 Reconciler and Orphan Garbage Collection
In local offline mode, `neargpu-local-reconciler` SHALL poll `ec2:DescribeInstances` on `aws/aws-emulator`, spawn a local `node-agent` subprocess for each active managed instance, stop the subprocess together with the engine it started when the instance terminates or the reconciler itself exits, and terminate orphaned emulated EC2 instances whose `join_token` is expired or rejected.

#### Scenario: Reconciler cleans up terminated or stale emulated instances
- **WHEN** an emulated EC2 instance transitions to `terminated` or its spawned `node-agent` exits due to an expired `join_token`
- **THEN** the reconciler SHALL terminate the local process (or call `ec2:TerminateInstances` for stale orphans) so GPU memory is reclaimed immediately

#### Scenario: Engine stops together with its emulated instance
- **WHEN** an emulated EC2 instance with a warm worker transitions to `terminated`
- **THEN** the reconciler SHALL send the worker `SIGTERM`, let it unload its engine, and leave no engine process of that worker running

#### Scenario: Worker does not stop in time
- **WHEN** a worker is still running `ENGINE_STOP_GRACE_SEC` plus five seconds after the reconciler asked it to stop
- **THEN** the reconciler SHALL kill the worker and the engine it started

#### Scenario: Quitting the reconciler while workers are running
- **WHEN** the reconciler receives `SIGINT` or `SIGTERM` while it has running workers
- **THEN** it SHALL stop them in the same way and exit only once they are gone

### Requirement: Standby Remote Node Mode and Outbound Reverse WebSocket Tunnel
`neargpu-node-agent` SHALL support a `standby` mode (and tunnel transport for NAT workers) that dials `ws://` or `wss://` `/internal/tunnel` with `x-cluster-token` and periodic `Ping`/`Pong` keepalives, wakes `llama-server` or `mistralrs` on `127.0.0.1` on Gateway `spawn` frames, multiplexes `/v1/*` HTTP/SSE responses over the socket, and stops the engine on `stop` frames.

#### Scenario: Remote Mac standby agent wakes local engine and streams over reverse tunnel
- **WHEN** `neargpu-node-agent standby` is connected to `/internal/tunnel` at `0 MB` GPU usage and receives a `spawn` control frame followed by a proxied `/v1/chat/completions` stream request
- **THEN** the agent SHALL verify/pull sharded weights, boot `llama-server` on `127.0.0.1`, stream SSE response chunks over the outbound WebSocket, and kill `llama-server` when a `stop` control frame arrives

### Requirement: Speculative Decoding Argument Translation and Draft Sync
When `engine_config.speculative_decoding` is configured on a `llama-server` bootstrap payload, `neargpu-node-agent` SHALL pass the matching `--spec-type` and N-gram or draft-token flags (`--spec-ngram-mod-n-min`, `--spec-ngram-mod-n-max`, `--spec-ngram-mod-n-match`, or `--spec-draft-n-max`), synchronizing any referenced `draft_model_s3_uri` into the local weight cache first.

#### Scenario: Launching llama-server with zero-draft N-gram speculative decoding
- **WHEN** `neargpu-node-agent` starts `llama-server` with `speculativeDecoding: { mode: "ngram-mod", nMin: 16, nMax: 48, nMatch: 12 }`
- **THEN** it SHALL launch `llama-server` with `--spec-type ngram-mod --spec-ngram-mod-n-min 16 --spec-ngram-mod-n-max 48 --spec-ngram-mod-n-match 12` and pass `/health` before registering ready

### Requirement: S3 LoRA Adapter Synchronization and Scaled Mounting
When `bootstrap.lora_adapters` is non-empty, `neargpu-node-agent` (across direct, ephemeral tunnel, and `standby` modes) SHALL pull and cache each adapter `.gguf` from S3-compatible storage and pass `--lora-scaled <local_path>:<scale>,...` when starting `llama-server`.

#### Scenario: Syncing and mounting a LoRA adapter on worker startup
- **WHEN** a worker boots with a `WorkerBootstrapPayload` containing a LoRA adapter `{ id: "repo-style", s3Uri: "s3://inference-weights/adapters/repo-style.gguf", scale: 0.75 }`
- **THEN** `neargpu-node-agent` SHALL verify or pull the adapter shards into its cache directory and pass `--lora-scaled <cached_adapter_path>:0.75` to `llama-server`

### Requirement: Standby Interconnect Advertisement and Gang Rank Lifecycle
`neargpu-node-agent standby` SHALL accept optional `--peer-addr <ip>` and `--rdma-device <iface>` flags and advertise them in `StandbyHello`, and when `SpawnEngine` carries a `gang` configuration, Rank `0` SHALL expose the local HTTP inference endpoint while follower ranks (`rank >= 1`) execute headless collective workers without opening external HTTP ports.

#### Scenario: Advertising Thunderbolt peer IP and RDMA interface on standby connect
- **WHEN** `neargpu-node-agent standby` starts with `--peer-addr 169.254.10.1 --rdma-device rdma_en2`
- **THEN** its initial `StandbyHello` frame on `/internal/tunnel` SHALL include `peerAddr: "169.254.10.1"` and `rdmaDevice: "rdma_en2"`

#### Scenario: Booting Rank 0 head server and Rank 1 follower worker in a two-node gang
- **WHEN** `neargpu-node-agent` receives `SpawnEngine` with `gang: { worldSize: 2, rank: 0 }` on Node 0 and `gang: { worldSize: 2, rank: 1 }` on Node 1
- **THEN** both ranks SHALL sync model weights from S3 cache, confirm local collective peer readiness, report `EngineReady` (with Rank `0` serving HTTP on `127.0.0.1`), and terminate their child processes cleanly on `StopEngine`

### Requirement: MLX Distributed and mistral.rs Ring Engine Configurations
The worker node agent SHALL support `engine: "mlx"` (writing MLX `jaccl` RDMA device-mesh or TCP `ring` hostfiles and rank environment variables) and SHALL inject `RING_CONFIG` JSON plus `MISTRALRS_NO_NCCL=1` when launching multi-rank `engine: "mistral-rs"` workers.

#### Scenario: Generating MLX jaccl and ring distributed hostfiles
- **WHEN** `neargpu-node-agent` prepares an `engine: "mlx"` launch with `gang.transport: "jaccl"` or `gang.transport: "ring"`
- **THEN** it SHALL materialize the corresponding MLX hostfile JSON and pass `MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_HOSTFILE`, and transport environment variables to the MLX runner subprocess

#### Scenario: Injecting RING_CONFIG for multi-rank mistral.rs launches
- **WHEN** `neargpu-node-agent` starts `engine: "mistral-rs"` with a multi-rank `gang` configuration
- **THEN** it SHALL write a rank-specific `RING_CONFIG` JSON file and set `RING_CONFIG` and `MISTRALRS_NO_NCCL=1` on the `mistralrs` child process

### Requirement: Directory Tarball S3 Sync and Networked Overflow Fallback
The worker node agent SHALL pack directory checkpoints as tar archives during `seed-s3`, unpack tar-backed manifests atomically in `WORKER_CACHE_DIR`, and fetch missing local-emulator overflow shards from the gateway's `/internal/s3-overflow/{bucket}/{shard_file}` route.

#### Scenario: Seeding and syncing a multi-file MLX model directory across machines
- **WHEN** `seed-s3` uploads a local model directory and a remote worker without local `.data/s3-overflow/` access runs `ensure_weights_from_s3` with `gateway_control_url` and `cluster_token`
- **THEN** the worker SHALL pull S3 shards and any overflow shards via `/internal/s3-overflow/...`, unpack the directory into its local cache, and pass the unpacked directory path to the engine backend

### Requirement: Turnkey MLX Sharded Runner, OOM Guard, and Validated Ring Schemas
`MlxBackend` SHALL export `MLX_JACCL_COORDINATOR` and an `MLX_IBV_DEVICES` file, run model folders on `mlx-lm`'s own HTTP server with only the rank's share of the weights loaded, reject single-node fallback of single-file weights when `vramRequiredMb` exceeds Rank `0`'s `vramMb`, write `port`/`right_ip`/`right_port` in `mistral.rs` `RING_CONFIG`, and sync `draft-dflash2` draft weights.

#### Scenario: Starting a model folder across a gang
- **WHEN** the synced weights of an `engine: "mlx"` model are a folder, `MLX_DISTRIBUTED_BIN` is unset, and `MLX_PYTHON_BIN` (or `python3`) has `mlx-lm` 0.32 or later
- **THEN** every rank SHALL run `mlx-lm`'s server under the catalog model ID, with `--max-tokens` set to the context length unless `extraArgs` sets it, followed by `extraArgs`, and SHALL report `EngineReady` only after the model is loaded
- **AND** Rank `0` SHALL serve HTTP on `127.0.0.1` only, and no rank SHALL listen on another address except on its `peerAddr` until the ranks are connected

#### Scenario: Starting on a machine whose Python is slow
- **WHEN** Python needs many seconds to start and to import MLX on one rank
- **THEN** the worker SHALL wait for it for up to `ENGINE_READY_TIMEOUT_SEC` and SHALL NOT conclude that `mlx-lm` is missing

#### Scenario: Refusing a model folder without a usable mlx-lm
- **WHEN** the synced weights are a folder, `MLX_DISTRIBUTED_BIN` is unset, and the Python interpreter is missing, has no `mlx-lm`, or has a version older than 0.32
- **THEN** the worker SHALL fail the start with an error that names the interpreter and says what to install, and SHALL NOT start another engine instead

#### Scenario: Keeping requests from loading other models
- **WHEN** a request to a worker that runs a model folder names a draft model or an adapter that is not on the machine
- **THEN** the engine SHALL refuse the request without downloading anything, and SHALL answer the next request

#### Scenario: Refusing oversized single-node gang fallback when no MLX sharding runtime exists
- **WHEN** `MlxBackend` receives a `gang` bootstrap for single-file weights with `vramRequiredMb: 49152`, Rank `0` `vramMb: 32768`, and `MLX_DISTRIBUTED_BIN` is unset
- **THEN** `MlxBackend` SHALL return an explicit startup error rather than loading the unsharded model onto Rank `0`, allowing the gateway to fail over to `fallbackProviders`

#### Scenario: Writing valid mistral.rs RING_CONFIG and translating draft-dflash2 flags
- **WHEN** `neargpu-node-agent` prepares a multi-rank `mistral-rs` `RING_CONFIG` or starts `llama-server` with `speculativeDecoding.mode: "draft-dflash2"`
- **THEN** `RING_CONFIG` SHALL include `master_ip`, `master_port`, `port`, `right_ip`, `right_port`, `rank`, and `world_size` without port collision on Rank `0`, and `llama-server` SHALL receive `--spec-type draft-dflash2 --spec-draft-model <synced_draft_path>`

### Requirement: Opt-In Splash Engine Backend and Optional Soft Weight Release
The worker node agent SHALL support `engine: "splash"` (`SPLASH_BIN`), launching `splash serve` on `127.0.0.1` with `--model-dir`, a valid `OWNER/REPO` `--model` label, `--served-model-name` (`--announce-served-name`), `--max-context`, a `0700` `--cache-dir` (`--persistent-cache`), supervised defaults, any synced `--draft-model` folder, and `extra_args` without altering Hugging Face cache paths, calling `POST /v1/memory/release` on `StopEngine` when `SPLASH_SOFT_RELEASE=1`.

#### Scenario: Booting splash serve with persistent cache, draft weights, and supervised agent flags
- **WHEN** `neargpu-node-agent` starts an `engine: "splash"` bootstrap payload with `contextLength: 65536`, a synced draft model directory, and `extraArgs`
- **THEN** it SHALL ensure a `0700` persistent cache directory exists, spawn `splash serve` with `--model-dir <weights_path>`, `--persistent-cache`, `--cache-dir <cache_path>`, `--decode-gap 5000`, `--strict-thinking auto`, `--max-context 65536`, and `--draft-model <draft_path>`, and wait for `/health` `200 OK`

#### Scenario: Naming a model whose ID is not a repository name
- **WHEN** the model ID is `muse-glimmer-1.5-128k`, which has no `OWNER/` part
- **THEN** the worker SHALL pass a `--model` value that Splash accepts and SHALL pass `muse-glimmer-1.5-128k` as the served name, so that clients send and receive the catalog ID

#### Scenario: Refusing a draft model that is a single file
- **WHEN** the synced draft model of an `engine: "splash"` deployment is a file such as `draft.gguf`
- **THEN** the worker SHALL fail the start before spawning Splash, with an error that asks for a draft model directory

#### Scenario: Turning the persistent cache off
- **WHEN** `extraArgs` contains `--no-persistent-cache`
- **THEN** the worker SHALL pass neither `--persistent-cache` nor `--cache-dir`, and SHALL NOT pass `--no-persistent-cache` on to Splash

### Requirement: Graceful SIGTERM Engine Drain, Per-Chunk Idle Timeout, and Tunnel Stream Cancellation
When stopping a local child engine on `StopEngine` or worker shutdown, `neargpu-node-agent` SHALL send `SIGTERM` first and wait up to `ENGINE_STOP_GRACE_SEC` before sending `SIGKILL` so disk-backed prompt caches flush cleanly; for tunnelled HTTP requests, it SHALL apply a per-chunk stream silence timeout rather than a 300-second total stream cap and SHALL abort the in-flight local engine HTTP request immediately upon receiving `CancelHttpRequest`.

#### Scenario: Graceful SIGTERM allows engine prompt cache flush before exit
- **WHEN** `StopEngine` is received for a running child engine that traps `SIGTERM` to flush state and exits within `ENGINE_STOP_GRACE_SEC`
- **THEN** `neargpu-node-agent` SHALL deliver `SIGTERM`, observe the clean exit without sending `SIGKILL`, and reply `EngineStopped`

#### Scenario: Aborting an upstream engine stream on CancelHttpRequest
- **WHEN** `neargpu-node-agent` is streaming `/v1/chat/completions` from its local engine and receives `CancelHttpRequest { stream_id }` from the gateway
- **THEN** it SHALL abort the in-flight local HTTP stream task immediately so the local engine closes generation on that slot

### Requirement: MLX Gang Ranks Survive Idle Gaps and Client Disconnects
The built-in way to run MLX model folders SHALL keep every rank running while no request arrives, and SHALL make all ranks stop a reply on the same token, so that no request can leave the gang in a state that affects the next one.

#### Scenario: Answering after an idle gap
- **WHEN** a two-rank gang has answered a request and then receives none for a while
- **THEN** both ranks SHALL still be running and the next request SHALL be answered

#### Scenario: Answering after a client leaves mid-reply
- **WHEN** a client closes its connection while a streamed or a non-streamed reply is being generated, with or without a `seed`
- **THEN** all ranks SHALL stop that reply on the same token without generating the rest of it, and the next request SHALL receive an intact reply

#### Scenario: Dropping a request whose client left while it waited
- **WHEN** a client closes its connection while its request waits for an earlier reply to finish
- **THEN** all ranks SHALL stop that request no later than after its first tokens

### Requirement: Engine Failures Name Their Reason
When an engine that runs an MLX model folder exits during its start or later, the worker SHALL include the engine's last error message in what it reports to the gateway.

#### Scenario: Starting a model type that cannot be split
- **WHEN** a gang starts a model folder whose architecture `mlx-lm` cannot split
- **THEN** the engine SHALL exit on every rank, and the reported error SHALL contain the message that `mlx-lm` gave

### Requirement: Interruptible Engine Starts
A standby worker SHALL keep reading its tunnel while it downloads weights and starts an engine, and SHALL give up the start on `StopEngine`, on another `SpawnEngine`, on a lost connection and on shutdown. A weight download that is under way SHALL go on after the start was given up, as long as the worker runs.

#### Scenario: Stopping while the engine loads
- **WHEN** `StopEngine` arrives after the engine process was launched and before it is ready
- **THEN** the worker SHALL end the engine process and answer `EngineStopped` without waiting for the engine to become ready

#### Scenario: Starting again while an earlier download goes on
- **WHEN** a start is given up during a weight download, and another `SpawnEngine` for the same weights arrives before the download is complete
- **THEN** the worker SHALL wait for the running download instead of fetching the same file a second time, and SHALL start the engine from the finished file

### Requirement: Reporting Engines That Stop by Themselves
A standby worker SHALL watch the processes of its running engine, and SHALL send `engineExited` with the worker ID and the reason when one of them exits without having been asked to. It SHALL then stop what is left of that engine and stay connected for the next `SpawnEngine`. It SHALL NOT report a reply as ended before `engineExited` when the reply broke off because the engine had gone.

#### Scenario: An engine is killed by the operating system
- **WHEN** the engine process of a standby worker is killed after `EngineReady`
- **THEN** the worker SHALL send `engineExited` with the exit status at once, and a later `SpawnEngine` SHALL start a new engine

#### Scenario: An engine crashes in the middle of its own reply
- **WHEN** an engine that speaks HTTP/1.0 dies after it has sent a part of a reply
- **THEN** the worker SHALL send `engineExited` instead of a normal end of that reply

### Requirement: Cloud Workers Reconnect With Their Engine Loaded
When a worker in tunnel mode (`WORKER_USE_TUNNEL=1`) loses its connection to the gateway, or gets none at first, it SHALL keep its engine loaded and try again, with pauses that grow to at most 15 seconds. It SHALL present the same `join_token` each time. It SHALL also treat the connection as lost when nothing has arrived for 60 seconds.

#### Scenario: The gateway restarts
- **WHEN** the gateway is stopped and started again within the reconnection window
- **THEN** the worker SHALL reconnect and answer the next request without loading its model again

#### Scenario: The gateway cannot take the worker yet
- **WHEN** the gateway cannot be reached, a proxy in front of it answers with an error, or it closes the connection with any code other than `1008`
- **THEN** the worker SHALL try again

#### Scenario: The connection goes silent
- **WHEN** neither a frame nor a ping nor the answer to a ping has arrived for 60 seconds
- **THEN** the worker SHALL give up the connection and open a new one

### Requirement: Cloud Workers End When Nobody Needs Them
A worker in tunnel mode SHALL stop its engine and exit with status `0` when the gateway refuses it with WebSocket code `1008`, and when it has had no connection for as long as the idle timeout of its deployment.

#### Scenario: The gateway has given the machine up
- **WHEN** a worker reconnects after its window has ended, and the gateway refuses it
- **THEN** the worker SHALL stop its engine and exit without trying again

#### Scenario: The gateway stays away
- **WHEN** the gateway is switched off and does not come back
- **THEN** the worker SHALL exit once its idle timeout has passed since the connection was lost

### Requirement: Cloud Workers Report Their End
Before a worker in tunnel mode ends because its engine has exited by itself, or because it was asked to shut down, it SHALL send `engineExited` with the reason to the gateway. It SHALL then stop what is left of its engine and exit with status `0`.

#### Scenario: The engine of a cloud worker is killed
- **WHEN** the engine process is killed while the worker is connected
- **THEN** the worker SHALL send `engineExited` with the exit status and exit

#### Scenario: The provider stops the container
- **WHEN** a connected worker receives `SIGTERM`
- **THEN** it SHALL send `engineExited` before it closes the connection

### Requirement: Cluster Token Stays With the Gateway
The worker node agent and the local reconciler SHALL follow a redirect of the gateway only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the error SHALL name that server.

#### Scenario: A shard is fetched from an address that has moved
- **WHEN** a worker fetches an overflow shard, and the gateway's address answers with a redirect to another server
- **THEN** that server SHALL NOT get the cluster token, and the start SHALL fail with an error that names it

#### Scenario: A worker registers at an address without encryption
- **WHEN** a worker registers at an address with `http://`, and the server redirects to the same host with `https://`
- **THEN** the join token and the cluster token SHALL NOT be sent a second time, and the error SHALL name the address with `https://`

### Requirement: Rented Workers Report a Failed Start
When a worker on a rented machine cannot fetch its model or start its engine, it SHALL send the reason to the gateway before it exits, in at most 2,000 characters, and SHALL wait for the answer at most 10 seconds. It SHALL then exit with a status other than `0`, whatever the answer was, so that the provider can restart it.

#### Scenario: The storage refuses the key
- **WHEN** the storage answers the download of the model with `AccessDenied`
- **THEN** the worker SHALL report an error that contains `AccessDenied`, and exit with a status other than `0`

#### Scenario: An older gateway
- **WHEN** the gateway does not know such reports and answers with status `404`
- **THEN** the worker SHALL exit with the same status as after a report that was taken

#### Scenario: The gateway does not answer
- **WHEN** the gateway cannot be reached, or takes the connection and stays silent
- **THEN** the worker SHALL exit at most 10 seconds later, with the same status

### Requirement: Explanation of a Refusal by the Storage
When the storage refuses a download or an upload, the worker's error SHALL name the file that was asked for, and the status, the error code and the message of the storage's answer. It SHALL contain nothing else from that answer, and no message that repeats one of the worker's keys, because the errors of a standby node reach clients.

#### Scenario: The storage does not know the key
- **WHEN** Amazon S3 refuses a download with status `403`, the code `InvalidAccessKeyId`, a message and the ID of the key
- **THEN** the error SHALL contain the status, the code and the message, but not the ID

#### Scenario: The storage names the key in its message
- **WHEN** a storage refuses a download with the message `The key 'AKIA…' is not valid`, which holds the ID of the worker's key
- **THEN** the error SHALL contain the status and the code, and a note in place of the message

#### Scenario: A web page in place of the storage
- **WHEN** the address of the storage answers with status `403` and a web page of 20,000 characters
- **THEN** the error SHALL contain the status, and nothing of the page

#### Scenario: A file that is not a manifest
- **WHEN** the address of the storage answers every request with status `200` and a web page
- **THEN** the error SHALL say that the file is not the manifest of a model, and contain nothing of the page

#### Scenario: Nobody answers at the address
- **WHEN** no connection to the storage can be opened
- **THEN** the error SHALL say why, such as `Connection refused`

### Requirement: Rented Workers Quote `llama-server`
When `llama-server` exits during its start on a rented machine, the worker SHALL report its exit status and the lines in which it names the cause. These are not the last ones: after the cause, `llama-server` writes what follows from it. Every line SHALL still appear in the worker's own log. In what reaches clients, the worker SHALL NOT quote `llama-server`, because its lines can contain paths or parts of a request.

#### Scenario: A model file that was cut off
- **WHEN** `llama-server` cannot load a model file because its end is missing
- **THEN** the report SHALL contain `model is corrupted or incomplete`, and not only the last line, `exiting due to model loading error`

#### Scenario: A file that is no model
- **WHEN** `llama-server` marks `invalid magic characters` as an error, and then only writes that it has failed to load the model
- **THEN** the report SHALL contain `invalid magic characters`

#### Scenario: Too little memory
- **WHEN** `llama-server` exits because it cannot allocate memory for the model
- **THEN** the report SHALL contain the line that says so

#### Scenario: A mistyped engine flag
- **WHEN** `llama-server` exits with the single line `error: invalid argument: --no-such-flag`
- **THEN** the report SHALL contain that line

#### Scenario: The same failure on a standby Mac
- **WHEN** `llama-server` exits for the same reason on a standby node
- **THEN** the error SHALL name only the exit status, as before

### Requirement: Python Modules of the MLX Engine
The worker SHALL start `mlx-lm` in such a way that Python imports no module from the worker's cache, with every version of Python that `mlx-lm` can run on.

#### Scenario: A file named like a module of Python
- **WHEN** a worker starts `mlx-lm` while the folder of its starter script in the cache also contains `inspect.py`
- **THEN** that file SHALL NOT run, and the model SHALL load
