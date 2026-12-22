# Spec Delta

## ADDED Requirements

### Requirement: Atomic Multi-Node Gang Scheduling and Transport Selection
When claiming a `remote-node` provider with a `gang://` `endpointUrl`, the gateway SHALL verify that every member standby node is connected, idle, advertises a `peerAddr`, and collectively meets `model.vramRequiredMb`, select `jaccl` when all members report `rdmaDevice` (unless `transport=ring`) or `ring` otherwise, and coordinate Rank `0..N-1` `SpawnEngine` barriers while routing `/v1/*` traffic to Rank `0`.

#### Scenario: Pooling combined VRAM across a two-node standby gang
- **WHEN** two idle standby nodes (`mac-0` and `mac-1`, each `32768` MiB VRAM with `peerAddr` set) are connected to `/internal/tunnel` and a deployment requiring `49152` MiB VRAM targets `gang://mac-0,mac-1`
- **THEN** the gateway SHALL claim both nodes atomically, send rank-indexed `SpawnEngine` payloads (`rank: 0` and `rank: 1`, `worldSize: 2`), await `EngineReady` from both ranks, and proxy `/v1/chat/completions` through `mac-0`'s tunnel

#### Scenario: Failing over to cloud when any gang member is offline
- **WHEN** a deployment targets `gang://mac-0,mac-1` with `fallbackProviderIds: ["local-aws-emulator"]` and only `mac-0` is connected
- **THEN** the gateway SHALL leave `mac-0` unclaimed (`busy: false`) and provision the worker on `local-aws-emulator`

### Requirement: Coordinated Gang Teardown and Member Disconnect Fencing
The gateway SHALL treat all ranks of an active gang as one logical worker unit: dispatching `StopEngine` to every member rank simultaneously on idle timeout or boot failure, and immediately stopping surviving sibling ranks and evicting the logical worker if any member's WebSocket tunnel disconnects.

#### Scenario: Atomic idle scale-to-zero across all gang ranks
- **WHEN** an active two-node gang worker has zero in-flight requests for longer than `idle_timeout_sec`
- **THEN** the gateway SHALL dispatch `StopEngine` to both `rank: 0` and `rank: 1` and mark both standby nodes `busy: false`

#### Scenario: Fencing surviving ranks when a follower tunnel disconnects
- **WHEN** `rank: 1` disconnects from `/internal/tunnel` while a two-node gang is warm
- **THEN** the gateway SHALL immediately send `StopEngine` to `rank: 0`, release `rank: 0`'s busy lock, and evict the gang worker from the warm routing pool
