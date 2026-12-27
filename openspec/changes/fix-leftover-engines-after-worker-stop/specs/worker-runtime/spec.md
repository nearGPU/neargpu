# Worker Runtime Specification Delta

## MODIFIED Requirements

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
