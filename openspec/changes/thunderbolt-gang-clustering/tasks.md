# Tasks

## 1. Control Plane `"mlx"` Engine & `gang://` Provider Validation

- [x] 1.1 Extend `EngineKind` in `packages/db` (`src/schema.ts`) and `POST /api/v1/models` in `apps/control-plane` (`src/app.ts`) to accept `"mlx"`, add `gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]` validation on `POST /api/v1/providers` requiring at least two distinct member node IDs, add unit tests in `apps/control-plane/src/control-plane.test.ts`, and document `"mlx"` and `gang://` provider endpoints in `docs/api-reference.md`, verifying `bun run check` passes

## 2. Protocol & Gateway Atomic Multi-Node Gang Scheduling & Disconnect Fencing

- [x] 2.1 Add `EngineKind::Mlx`, `GangTransport` (`Jaccl`, `Ring`), `GangPeerSpec`, `GangBootstrapConfig`, and `StandbyHello` `peer_addr` / `rdma_device` fields in `crates/protocol`, implement deadlock-free atomic `gang://` claiming by combined VRAM, `auto`/`jaccl`/`ring` transport negotiation, Rank `0..N-1` `SpawnEngine` / `EngineReady` barriers, Rank `0` HTTP/SSE routing, atomic multi-rank `StopEngine` idle teardown, and mid-session member disconnect fencing in `crates/gateway` (`src/tunnel.rs`, `src/coordinator.rs`), and add Rust unit and integration tests in `crates/protocol` and `crates/gateway`, verifying `bun run check` passes

## 3. Worker Runtime Interconnect Flags, `MlxBackend` (`jaccl`/`ring`) & `MistralRsBackend` `RING_CONFIG`

- [x] 3.1 Add `--peer-addr` and `--rdma-device` flags to `neargpu-node-agent standby`, implement `MlxBackend` (`jaccl` RDMA device-mesh and TCP `ring` hostfile generation, `MLX_*` / `JACCL_*` env setup, Rank `0` HTTP vs follower headless collective lifecycle, and built-in native TCP ring collective worker for offline multi-rank execution) plus multi-rank `RING_CONFIG` / `MISTRALRS_NO_NCCL=1` injection on `MistralRsBackend` in `crates/node-agent` (`src/main.rs`, `src/tunnel.rs`, `src/engine.rs`), and add Rust unit and integration tests covering hostfile/`RING_CONFIG` generation and two-rank TCP ring startup/teardown, verifying `bun run check` passes

## 4. `ngpu` CLI Interconnect Flags & Multi-Mac Thunderbolt Documentation

- [ ] 4.1 Add `--peer-addr <ip>` and `--rdma-device <iface>` to `ngpu node join`, support `--engine mlx` on `ngpu models push`, and display standby `peerAddr` and RDMA capability in `ngpu fleet` in `packages/cli` (`src/cli.ts`), add CLI unit tests in `packages/cli/src/cli.test.ts`, and document Thunderbolt 4 (`ring`) and Thunderbolt 5 RDMA (`jaccl`) multi-Mac gang clustering in `docs/local-development.md`, `docs/cloud-deployment.md`, and `docs/developer-guide.md`, verifying `bun run check` passes

## 5. Offline End-to-End Two-Node Gang Pooling, Failover & Atomic Scale-to-Zero Verification

- [ ] 5.1 Extend `scripts/e2e-offline.ts` to join two `32 GB` standby nodes (`64 GB` combined) advertising `--peer-addr 127.0.0.1`, wake a `48 GB`-VRAM `"mlx"` `gang://` deployment across Rank `0` and Rank `1`, stream `/v1/chat/completions` through Rank `0`, verify atomic two-rank idle unload, and verify follower disconnect fencing + automatic cloud failover to `local-aws-emulator`, verifying `bun run check` and `bun run e2e:offline` pass

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `thunderbolt-gang-clustering` once all atomic task commits are reviewed and verified.
