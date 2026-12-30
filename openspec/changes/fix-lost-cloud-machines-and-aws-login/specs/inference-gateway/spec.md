# Inference Gateway Specification Delta

## MODIFIED Requirements

### Requirement: Crash-Safe Persistent Worker Lease Reconciliation
The gateway SHALL keep a lease for every cloud machine at the control plane (`POST /internal/leases`, `DELETE /internal/leases/:workerId`) from the moment the provider has returned the machine's ID until the provider has confirmed its deletion. At startup it SHALL go through the existing leases (`GET /internal/leases`): re-adopt reachable HTTP workers, wait for tunnel workers that had joined to reconnect, and delete every other machine.

#### Scenario: Reconciling persisted worker leases on gateway restart
- **WHEN** the gateway starts up and `GET /internal/leases` returns a persisted cloud worker lease whose HTTP endpoint is no longer reachable
- **THEN** the gateway SHALL invoke `ComputeProvider::terminate` for that `provider_instance_id` and delete the stale lease record once the provider has confirmed

#### Scenario: A tunnel worker returns after a gateway restart
- **WHEN** the gateway restarts while a cloud worker is connected over `/internal/tunnel`, and the worker reconnects within `WORKER_RECONNECT_TIMEOUT_SEC`
- **THEN** the gateway SHALL send it requests again without starting another machine

#### Scenario: The gateway stopped while a machine was starting
- **WHEN** the gateway starts up and finds the lease of a machine whose worker never joined
- **THEN** it SHALL delete that machine

#### Scenario: The control plane is away when the gateway starts
- **WHEN** `GET /internal/leases` fails at startup
- **THEN** the gateway SHALL ask again until it gets an answer, SHALL start no cloud machine before that, and SHALL close the connection of a cloud worker it does not know with WebSocket code `1013` (try again later)

#### Scenario: The provider of a lease cannot be resolved
- **WHEN** a lease arrives without its provider record, for example because the credentials cannot be decrypted
- **THEN** the gateway SHALL keep the lease, log an error that names the machine, and try again later

## ADDED Requirements

### Requirement: Cloud Machines Are Deleted Until the Provider Confirms
The gateway SHALL repeat a failed deletion of a cloud machine, with pauses that grow to at most five minutes, until the provider confirms it. It SHALL keep the lease until then, and SHALL delete each machine independently of all others. An answer that the machine is not known SHALL count as confirmation only if the machine was created at least five minutes ago.

#### Scenario: The provider refuses the first attempt
- **WHEN** the deletion of an idle machine is answered with status `500`, and the next attempt succeeds
- **THEN** the lease SHALL still exist after the first attempt and SHALL be removed after the second

#### Scenario: A worker never joins and the first attempt fails
- **WHEN** a machine's worker has not joined within `WORKER_JOIN_TIMEOUT_SEC`, and the first deletion fails
- **THEN** the gateway SHALL repeat the deletion until the provider confirms it

#### Scenario: A provider does not answer
- **WHEN** the deletion of one machine gets no answer, and a second machine becomes idle
- **THEN** the second machine SHALL be deleted without waiting for the first

#### Scenario: The provider does not know a new machine yet
- **WHEN** a machine was created one minute ago, and its deletion is answered with "not found"
- **THEN** the gateway SHALL keep the lease and try again

#### Scenario: The machine has already gone
- **WHEN** a machine was created an hour ago, and its deletion is answered with "not found"
- **THEN** the gateway SHALL remove the lease

### Requirement: Reconnection Window for Cloud Workers
When the tunnel of a cloud worker breaks, the gateway SHALL keep its machine for `WORKER_RECONNECT_TIMEOUT_SEC` (default `60`) and send it no requests. The worker SHALL still count as a replica: requests that no other worker can take SHALL wait for it instead of starting another machine. If it does not return in time, the gateway SHALL delete its machine and start a new one for the waiting requests.

#### Scenario: The worker returns in time
- **WHEN** the tunnel of the only worker breaks, a request arrives, and the worker reconnects within the window
- **THEN** that worker SHALL answer the request, and no second machine SHALL have been started

#### Scenario: The worker does not return
- **WHEN** a request is waiting for a worker whose window ends without a reconnection
- **THEN** the gateway SHALL delete the worker's machine, and a new machine SHALL answer the request

#### Scenario: Another replica is connected
- **WHEN** one of two replicas loses its tunnel
- **THEN** requests SHALL go to the other replica without waiting

#### Scenario: The idle timeout ends inside the window
- **WHEN** a worker without a tunnel has had no request for longer than `idle_timeout_sec`
- **THEN** the gateway SHALL delete its machine without waiting for the window to end

#### Scenario: The window is switched off
- **WHEN** `WORKER_RECONNECT_TIMEOUT_SEC` is `0` and the tunnel of a cloud worker breaks
- **THEN** the gateway SHALL delete its machine at once

### Requirement: Identity of Returning Cloud Workers
The gateway SHALL take back a cloud worker only when it presents the `join_token` that its machine was started with. It SHALL take the worker ID, model and deployment from its own records and not from the worker's message. A used token SHALL NOT register another worker, and a lease SHALL hold the token only as a hash.

#### Scenario: A worker returns before its old connection has ended
- **WHEN** a worker presents its `join_token` on a new connection while the gateway still considers the old one open
- **THEN** the new connection SHALL replace the old one, and the end of the old one SHALL NOT take the worker out of rotation

#### Scenario: Nobody knows the worker
- **WHEN** a cloud worker presents a token that belongs to no machine, or to one that is being deleted
- **THEN** the gateway SHALL close the connection with WebSocket code `1008`, which tells the worker to end

#### Scenario: The message names another model
- **WHEN** a returning worker's message names another model than the one its machine was started for
- **THEN** the gateway SHALL go on using it only for the model in its own records

### Requirement: Silent Tunnels of Cloud Workers
The gateway SHALL treat the tunnel of a cloud worker as broken when nothing has arrived through it for 60 seconds, not even a ping or the answer to one.

#### Scenario: A machine freezes while a request waits
- **WHEN** a cloud worker stops reacting without closing its connection, and a request is waiting for its reply
- **THEN** the gateway SHALL end that request with an error within 90 seconds and SHALL send the worker no further requests unless it reconnects

### Requirement: Cloud Workers That Report Their End
When a cloud worker sends `engineExited`, the gateway SHALL fail its open replies with the reported reason and SHALL delete its machine at once, without a reconnection window.

#### Scenario: The engine of a cloud worker crashes
- **WHEN** a cloud worker reports that its engine has exited
- **THEN** the gateway SHALL delete the machine, and the next request SHALL start a new one

### Requirement: Fleet State of Cloud Machines
`GET /internal/fleet` SHALL list every cloud machine from its creation until its confirmed deletion with one of the states `starting`, `ready`, `reconnecting` and `deleting`, and SHALL include the last error of a deletion that has failed.

#### Scenario: A deletion keeps failing
- **WHEN** a provider refuses to delete an idle machine
- **THEN** the fleet SHALL list the machine with its provider ID, the state `deleting` and the last error
