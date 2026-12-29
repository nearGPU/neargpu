# Inference Gateway Specification Delta

## MODIFIED Requirements

### Requirement: Per-Chunk Stream Silence Timeout and Configurable Startup Budgets
The gateway SHALL enforce a configurable response-header timeout and a per-chunk stream silence timeout (`UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`, defaulting to `300` seconds of inactivity between chunks) rather than capping total wall-clock stream duration at 300 seconds, and SHALL allow configuring cold-start acquisition, standby engine spawn, and engine stop timeouts via environment variables.

#### Scenario: Long-running streaming response continues past five minutes while chunks arrive
- **WHEN** an inference stream actively emits SSE chunks for longer than the per-chunk silence threshold without stalling between chunks
- **THEN** the gateway SHALL continue streaming the complete response to the client without terminating the request at total wall-clock timeout

#### Scenario: Stalled upstream stream fails once silence exceeds idle threshold
- **WHEN** an active upstream response stream emits no bytes for longer than `UPSTREAM_STREAM_IDLE_TIMEOUT_SEC`
- **THEN** the gateway SHALL terminate the stalled upstream stream, end the client's stream with an error event, and release the worker lease

## ADDED Requirements

### Requirement: Prompt and Accurate Start Failures on Standby Nodes
When a gang member fails while the gang starts, the gateway SHALL stop all members and fail the start within seconds, without waiting for the members that are still starting. The error SHALL name each member that failed with its reason, and the members that were still starting. When a start times out, on a gang or on a single standby node, the gateway SHALL send `StopEngine` to the nodes it had claimed.

#### Scenario: One member fails while another is still loading
- **WHEN** `mac-1` answers `SpawnEngine` with an `EngineError` while `mac-0` is still loading
- **THEN** the gateway SHALL send `StopEngine` to both members and fail the request with an error that gives `mac-1`'s reason and lists `mac-0` as still starting

#### Scenario: A member does not become ready in time
- **WHEN** `mac-0` reports `EngineReady` and `mac-1` reports nothing within `STANDBY_SPAWN_TIMEOUT_SEC`
- **THEN** the error SHALL name `mac-1` and not `mac-0` as the member that was not ready, and both members SHALL receive `StopEngine`

### Requirement: Recovery From an Engine That Stopped by Itself
When a standby node reports `engineExited` for the worker it is running, the gateway SHALL take that worker out of rotation, stop the engines on all of its nodes, and fail its open replies with the reported reason. It SHALL ignore reports about workers that the node no longer runs.

#### Scenario: A follower crashes while the gang writes a reply
- **WHEN** `mac-1` sends `engineExited` while a two-node gang is streaming a reply through `mac-0`
- **THEN** the client's reply SHALL end with an error that names `mac-1` and the reason, `mac-0` SHALL receive `StopEngine`, and the next request SHALL start the gang again

#### Scenario: An engine stops while its gang is still starting
- **WHEN** `mac-1` has reported `EngineReady` and then sends `engineExited` while `mac-0` is still loading
- **THEN** the start SHALL fail with `mac-1`'s reason, and no worker SHALL be added to the routing pool

#### Scenario: The engine of a single standby node crashes
- **WHEN** a standby node without a gang sends `engineExited` between two requests
- **THEN** the next request SHALL wake the node again instead of being sent to the engine that is gone

### Requirement: Broken Streams End With an Error
The gateway SHALL end a streamed reply with an error event in the format of the endpoint, and without `[DONE]`, when the event stream from the engine fails or ends before a finish reason, `[DONE]`, `message_stop` or an error event of its own has arrived. A streamed request that already has its `200 OK` SHALL get such an event too when no worker can be started for it and when the engine refuses it.

#### Scenario: The engine dies in the middle of a reply
- **WHEN** the connection to the engine closes after some chunks of a streamed `/v1/chat/completions` reply and before its last one
- **THEN** the client SHALL receive the chunks that arrived, followed by a `data:` event with an `error` object

#### Scenario: A complete reply stays as it is
- **WHEN** an upstream event stream ends after `[DONE]`, or after a chunk with a `finish_reason`
- **THEN** the gateway SHALL pass it on unchanged

#### Scenario: An engine refuses the request that woke it
- **WHEN** a streamed `/v1/messages` request wakes an engine, and the engine answers with status `400` and a JSON error
- **THEN** the client SHALL receive an `event: error` with the engine's message instead of the JSON body
