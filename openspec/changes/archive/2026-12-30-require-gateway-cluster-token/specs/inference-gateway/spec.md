## MODIFIED Requirements

### Requirement: Authenticated Remote Worker Control Plane
The gateway SHALL advertise a configurable `GATEWAY_PUBLIC_CONTROL_URL` in worker bootstrap payloads and expose `/internal/bootstrap/{join_token}`, `/internal/nodes/register`, and `/internal/nodes/heartbeat` over public HTTPS, protected by a shared cluster token and one-time `join_token` verification. While `GATEWAY_CLUSTER_TOKEN` is unset or blank, the gateway SHALL NOT start, and its error SHALL name the variable.

#### Scenario: Remote GPU worker registers over public ingress with valid tokens
- **WHEN** a remote `neargpu-node-agent` posts `NodeRegistrationRequest` to `GATEWAY_PUBLIC_CONTROL_URL` carrying a valid `x-cluster-token` header and matching one-time `join_token`
- **THEN** the gateway SHALL accept the worker into the routing pool and consume the one-time `join_token`

#### Scenario: Rejecting remote worker registration without valid cluster token
- **WHEN** a client posts to `/internal/nodes/register` on public ingress with a missing or invalid `x-cluster-token`
- **THEN** the gateway SHALL reject the request with HTTP `401 Unauthorized`

#### Scenario: Refusing to start without a cluster token
- **WHEN** the gateway is started while `GATEWAY_CLUSTER_TOKEN` is unset, empty or only whitespace
- **THEN** it SHALL exit with an error that names `GATEWAY_CLUSTER_TOKEN`, without listening on any address
