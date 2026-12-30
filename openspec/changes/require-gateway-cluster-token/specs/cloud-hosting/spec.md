## ADDED Requirements

### Requirement: Missing Cluster Token on Cloudflare
While `GATEWAY_CLUSTER_TOKEN` is unset or blank, the Cloudflare Gateway Worker SHALL answer every request with HTTP `500` and an error that names the variable, and SHALL NOT start the Gateway container.

#### Scenario: A request arrives before the token is set
- **WHEN** a request for `/v1/models` arrives while `GATEWAY_CLUSTER_TOKEN` is unset
- **THEN** the Worker SHALL answer `500`, name `GATEWAY_CLUSTER_TOKEN` and leave the container stopped
