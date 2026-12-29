# Worker Runtime Specification Delta

## MODIFIED Requirements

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

## ADDED Requirements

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
