# Proposal

## Why

Large open-weights coding models (70B to 400B+ parameters) often exceed the unified memory of a single Apple Silicon workstation, even when two or more Macs sit cabled together via Thunderbolt 4 IP bridges or Thunderbolt 5 RDMA (`jaccl`) with enough combined memory to serve the model at zero cloud cost. Today `nearGPU` schedules each standby `remote-node` Mac independently (`1 request -> 1 node`), so models whose `vramRequiredMb` exceeds any individual Mac's memory cannot pool multiple local Macs as a single scale-to-zero logical GPU worker.

## What Changes

- **Control Plane `"mlx"` Engine & Gang Provider Topology (`packages/db`, `apps/control-plane`)**: Extend the model catalog's `engine` enum with `"mlx"` alongside `"llama-server"` and `"mistral-rs"`, and allow `"remote-node"` providers to specify `gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]` endpoints defining ordered multi-Mac Thunderbolt gangs.
- **Standby Interconnect Metadata & Gang Coordination (`crates/protocol`, `crates/gateway`)**:
  - Extend `StandbyHello` and `/internal/fleet` snapshots with optional `peerAddr` (Thunderbolt Bridge IP or local loopback address) and `rdmaDevice` (macOS 26.2+ Thunderbolt 5 RDMA interface) metadata.
  - Extend `TunnelRegistry` to parse `gang://` provider selectors, verify that the sum of member nodes' `vram_mb` satisfies `model.vram_required_mb` and all member nodes advertise required peer/RDMA connectivity, claim all `N` nodes atomically under one shared logical `worker_id`, and fail over cleanly to `fallbackProviders` when any gang member is offline or busy.
  - Inject `GangBootstrapConfig` (`gangId`, `worldSize`, `rank`, `transport: jaccl | ring`, `coordinatorAddr`, and ordered `peers` with deterministic collective ports) into each member's `SpawnEngine` bootstrap payload, await `EngineReady` across all `N` ranks before routing `/v1/*` HTTP/SSE exclusively through Rank `0`'s WebSocket tunnel, and fence the entire gang by dispatching `StopEngine` across all `N` ranks simultaneously on idle timeout, boot failure, or mid-session disconnect of any member rank.
- **Distributed Worker Engine Backends (`crates/node-agent`)**:
  - Add `MlxBackend` (`engine: "mlx"`), generating MLX distributed `jaccl` RDMA device-mesh or TCP `ring` hostfiles and rank environment variables (`MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_HOSTFILE`, `JACCL_*`), launching Rank `0` as the local HTTP inference endpoint while Ranks `1..N-1` run headless collective shard workers with coordinated TCP/RDMA readiness handshakes and clean process teardown.
  - Extend `MistralRsBackend` (`engine: "mistral-rs"`) to emit `RING_CONFIG` JSON and `MISTRALRS_NO_NCCL=1` when `bootstrap.gang` is present so Rust `mistralrs` (`metal` + `ring`) participates in multi-Mac Thunderbolt rings for `.gguf` and `.safetensors` models.
- **Operator CLI Interconnect Flags (`packages/cli`)**: Add `--peer-addr <ip>` and `--rdma-device <iface>` to `ngpu node join`, accept `--engine mlx` on `ngpu models push`, and surface gang peer/RDMA metadata in `ngpu fleet`.
- **Non-Goals**:
  - Running tensor-parallel or pipeline-parallel collective operations across public WAN links or through the Gateway's WebSocket tunnel (all collective traffic stays strictly on the local Thunderbolt / LAN fabric between gang members).
  - Dynamic elastic adding or removing of ranks inside an already-running inference forward pass without restarting the gang.
  - Modifying existing single-node `remote-node` (`endpointUrl: null` or `node://<nodeId>`) or cloud GPU provider behavior.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `control-plane`: Accept `"mlx"` as a catalog `engine` kind on `POST /api/v1/models` and support `gang://<node0>,<node1>[,...][?transport=auto|jaccl|ring]` `endpointUrl` values on `"remote-node"` compute providers.
- `inference-gateway`: Track standby node `peerAddr` and `rdmaDevice` capabilities, atomically claim multi-node `gang://` standby clusters by combined VRAM, coordinate Rank `0..N-1` `SpawnEngine` / `EngineReady` barriers while routing `/v1/*` traffic to Rank `0`, and fence all ranks together on idle timeout, startup failure, or member disconnect (failing over to `fallbackProviders` when the gang cannot form).
- `worker-runtime`: Advertise `--peer-addr` and `--rdma-device` on `neargpu-node-agent standby`, implement `MlxBackend` (`jaccl` RDMA and `ring` hostfile generation + Rank `0` HTTP / follower rank collective lifecycle), and inject `RING_CONFIG` for multi-rank `MistralRsBackend` launches.
- `operator-cli`: Accept `--peer-addr` and `--rdma-device` on `ngpu node join`, accept `--engine mlx` on `ngpu models push`, and display standby interconnect metadata in `ngpu fleet`.

## Impact

- **Database & Control Plane (`packages/db`, `apps/control-plane`)**: `EngineKind` union, `POST /api/v1/models` engine validation, `gang://` URL validation tests, and `docs/api-reference.md`.
- **Protocol, Gateway & Worker Sidecar (`crates/protocol`, `crates/gateway`, `crates/node-agent`)**: `StandbyHello`, `GangBootstrapConfig`, `TunnelRegistry` atomic gang lifecycle & disconnect fencing, `MlxBackend` + `MistralRsBackend` distributed config generation, and native compiled Swift/Rust distributed ring/RDMA runner support.
- **Operator CLI & Documentation (`packages/cli`, `docs/`)**: `ngpu node join`, `ngpu models push`, `ngpu fleet`, `docs/local-development.md`, `docs/cloud-deployment.md`, and `docs/developer-guide.md`.
- **Offline End-to-End Verification (`scripts/e2e-offline.ts`)**: Verify a 2-rank standby gang (`32 GB + 32 GB = 64 GB`) pooling memory on one machine over local TCP `ring` to serve a `48 GB`-VRAM deployment via Rank `0`, fail over to `local-aws-emulator` when one gang member disconnects, and unload both ranks atomically on idle timeout.
