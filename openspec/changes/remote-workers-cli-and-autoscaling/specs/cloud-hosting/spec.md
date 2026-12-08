# Spec Delta

## ADDED Requirements

### Requirement: Cloudflare Containers Durable-Object Gateway Routing
The repository SHALL include a Cloudflare Worker + Container configuration (`infra/cloudflare-gateway/`) using `scheduling_policy = "durable_object"` so that all `/v1/*` HTTP/SSE requests and `/internal/tunnel` `Upgrade: websocket` worker connections route deterministically to a single named `gateway.Dockerfile` instance.

#### Scenario: Forwarding WebSocket worker upgrades and SSE inference to the same Gateway container
- **WHEN** the Cloudflare Gateway Worker receives an `Upgrade: websocket` request on `/internal/tunnel` or an HTTP request on `/v1/chat/completions`
- **THEN** it SHALL resolve the singleton Durable Object container stub by constant name and forward the request without dropping `Upgrade`, `Authorization`, or `x-cluster-token` headers
