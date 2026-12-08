# Spec Delta

## ADDED Requirements

### Requirement: Reverse WebSocket Worker Tunnel Termination and Multiplexing
The gateway SHALL expose `GET /internal/tunnel` (authenticated by `x-cluster-token`) to accept outbound WebSocket connections from standby or NAT-isolated GPU workers, maintain periodic keepalives, dispatch `spawn` and `stop` control frames, and proxy both JSON and streaming SSE `/v1/*` inference requests over `tunnel://<worker_id>` sessions without opening inbound ports on workers.

#### Scenario: Proxying a streaming completion over a worker WebSocket tunnel
- **WHEN** a standby worker is connected via `/internal/tunnel` and a client posts a streaming `/v1/chat/completions` request
- **THEN** the gateway SHALL wake the standby worker over the WebSocket if cold, stream SSE token chunks back to the client with full TTFT and token telemetry, and send a `stop` frame once `idle_timeout_sec` elapses

### Requirement: Multi-Replica Concurrency Autoscaling and Ordered Provider Failover
When all active workers for a deployment have `in_flight >= max_concurrent_per_worker` and active replicas are below `max_replicas`, the gateway SHALL provision additional workers up to `max_replicas`, preferring available `"remote-node"` standby nodes first and failing over across `provider_id` and `fallback_provider_ids` in order when a provider has no capacity or errors.

#### Scenario: Scaling out to a fallback cloud provider when local standby is saturated or offline
- **WHEN** a deployment specifies `providerId` as `"remote-node"` with `fallbackProviderIds: ["local-aws-emulator"]` and `maxReplicas: 2`, and concurrent requests exceed the single standby node's capacity (or no standby node is connected)
- **THEN** the gateway SHALL automatically spawn an overflow worker on the fallback provider up to `maxReplicas` and scale it back down once idle

### Requirement: Crash-Safe Persistent Worker Lease Reconciliation
The gateway SHALL record active worker leases to the control plane (`POST /internal/leases`, `DELETE /internal/leases/:workerId`) and reconcile existing leases via `GET /internal/leases` on startup—re-adopting reachable HTTP workers and terminating unreachable or orphaned cloud provider instances.

#### Scenario: Reconciling persisted worker leases on gateway restart
- **WHEN** the gateway starts up and `GET /internal/leases` returns a persisted cloud worker lease whose endpoint is no longer reachable
- **THEN** the gateway SHALL invoke `ComputeProvider::terminate` for that `provider_instance_id` and delete the stale lease record
