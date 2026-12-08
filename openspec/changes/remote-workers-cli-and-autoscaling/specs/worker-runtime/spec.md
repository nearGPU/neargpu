# Spec Delta

## ADDED Requirements

### Requirement: Standby Remote Node Mode and Outbound Reverse WebSocket Tunnel
`neargpu-node-agent` SHALL support a `standby` mode (and tunnel transport for NAT workers) that dials `ws://` or `wss://` `/internal/tunnel` with `x-cluster-token` and periodic `Ping`/`Pong` keepalives, wakes `llama-server` or `mistralrs` on `127.0.0.1` on Gateway `spawn` frames, multiplexes `/v1/*` HTTP/SSE responses over the socket, and stops the engine on `stop` frames.

#### Scenario: Remote Mac standby agent wakes local engine and streams over reverse tunnel
- **WHEN** `neargpu-node-agent standby` is connected to `/internal/tunnel` at `0 MB` GPU usage and receives a `spawn` control frame followed by a proxied `/v1/chat/completions` stream request
- **THEN** the agent SHALL verify/pull sharded weights, boot `llama-server` on `127.0.0.1`, stream SSE response chunks over the outbound WebSocket, and kill `llama-server` when a `stop` control frame arrives
