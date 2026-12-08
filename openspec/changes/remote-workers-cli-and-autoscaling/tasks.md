# Tasks

## 1. Control Plane Fallback Topologies, Worker Leases & Key Revocation

- [x] 1.1 Add `"remote-node"` provider kind, idempotent `fallback_provider_ids` and `max_concurrent_per_worker` columns on `deployments`, `worker_leases` table and `/internal/leases` CRUD endpoints, and `GET /api/v1/keys` + `DELETE /api/v1/keys/:id` routes (`packages/db`, `apps/control-plane`, `docs/api-reference.md`), verifying unit and migration tests pass via `bun test` and `bun run typecheck`

## 2. Reverse WebSocket Worker Tunnel & Standby Node Mode

- [ ] 2.1 Add WebSocket tunnel frames and `ProviderKind::RemoteNode` in `crates/protocol`, implement `GET /internal/tunnel` WebSocket termination and `tunnel://<worker_id>` HTTP/SSE stream multiplexing in `crates/gateway`, and implement `neargpu-node-agent standby` (and `WORKER_USE_TUNNEL` transport) using locked `tokio-tungstenite` / `tokio-rustls` with `20s` `Ping`/`Pong` keepalives in `crates/node-agent`, verifying tunnel unit tests pass via `cargo test --workspace --offline`

## 3. Multi-Replica Autoscaling, Local-First Failover & Lease Reconciliation

- [ ] 3.1 Extend `ScaleToZeroCoordinator` in `crates/gateway/src/coordinator.rs` to autoscale `1 -> maxReplicas` when active workers reach `maxConcurrentPerWorker`, prefer connected `"remote-node"` standby workers before failing over across ordered `fallbackProviders`, and persist/reconcile `worker_leases` on startup, verifying autoscaling, failover, and lease-reconcile unit tests pass via `cargo test --workspace --offline`

## 4. Operator CLI (`ngpu`) & Cloudflare Durable-Object Gateway Target

- [ ] 4.1 Create `@neargpu/cli` (`packages/cli` and root `package.json` `ngpu` script) implementing `login` (email and `deviceAuthorization` flow), `providers`, `models push/list`, `deployments`, `keys create/list/revoke`, `node join`, `fleet`, and `usage` with `0600` config file persistence, verifying CLI unit tests pass via `bun test` and `bun run typecheck`
- [ ] 4.2 Add Cloudflare Containers Durable-Object Gateway wrapper (`infra/cloudflare-gateway/wrangler.jsonc`, `infra/cloudflare-gateway/src/index.ts`) pinning HTTP/SSE and `Upgrade: websocket` `/internal/tunnel` requests to a singleton `gateway.Dockerfile` instance, and document multi-Mac standby, Cloudflare Tunnel/Containers, and `ngpu` CLI workflows in `docs/local-development.md`, `docs/cloud-deployment.md`, and `README.md`, verifying unit tests and typecheck via `bun test` and `bun run typecheck`

## 5. Offline End-to-End Standby Tunnel & Failover Verification

- [ ] 5.1 Extend `scripts/e2e-offline.ts` to verify `ngpu` CLI key/catalog operations, streaming inference over a reverse-WebSocket `neargpu-node-agent standby` worker on `/internal/tunnel`, and automatic failover to `aws/aws-emulator` EC2 when standby capacity is offline, verifying `bun test`, `cargo test --workspace --offline`, and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `remote-workers-cli-and-autoscaling` once all atomic task commits are reviewed and verified.
