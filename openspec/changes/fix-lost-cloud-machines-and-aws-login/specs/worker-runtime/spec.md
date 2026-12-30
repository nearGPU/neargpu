# Worker Runtime Specification Delta

## ADDED Requirements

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
