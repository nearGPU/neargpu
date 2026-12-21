# Spec Delta

## ADDED Requirements

### Requirement: Standby Interconnect Advertisement and Gang Rank Lifecycle
`neargpu-node-agent standby` SHALL accept optional `--peer-addr <ip>` and `--rdma-device <iface>` flags and advertise them in `StandbyHello`, and when `SpawnEngine` carries a `gang` configuration, Rank `0` SHALL expose the local HTTP inference endpoint while follower ranks (`rank >= 1`) execute headless collective workers without opening external HTTP ports.

#### Scenario: Advertising Thunderbolt peer IP and RDMA interface on standby connect
- **WHEN** `neargpu-node-agent standby` starts with `--peer-addr 169.254.10.1 --rdma-device rdma_en2`
- **THEN** its initial `StandbyHello` frame on `/internal/tunnel` SHALL include `peerAddr: "169.254.10.1"` and `rdmaDevice: "rdma_en2"`

#### Scenario: Booting Rank 0 head server and Rank 1 follower worker in a two-node gang
- **WHEN** `neargpu-node-agent` receives `SpawnEngine` with `gang: { worldSize: 2, rank: 0 }` on Node 0 and `gang: { worldSize: 2, rank: 1 }` on Node 1
- **THEN** both ranks SHALL sync model weights from S3 cache, confirm local collective peer readiness, report `EngineReady` (with Rank `0` serving HTTP on `127.0.0.1`), and terminate their child processes cleanly on `StopEngine`

### Requirement: MLX Distributed and mistral.rs Ring Engine Configurations
The worker node agent SHALL support `engine: "mlx"` (writing MLX `jaccl` RDMA device-mesh or TCP `ring` hostfiles and rank environment variables) and SHALL inject `RING_CONFIG` JSON plus `MISTRALRS_NO_NCCL=1` when launching multi-rank `engine: "mistral-rs"` workers.

#### Scenario: Generating MLX jaccl and ring distributed hostfiles
- **WHEN** `neargpu-node-agent` prepares an `engine: "mlx"` launch with `gang.transport: "jaccl"` or `gang.transport: "ring"`
- **THEN** it SHALL materialize the corresponding MLX hostfile JSON and pass `MLX_RANK`, `MLX_WORLD_SIZE`, `MLX_HOSTFILE`, and transport environment variables to the MLX runner subprocess

#### Scenario: Injecting RING_CONFIG for multi-rank mistral.rs launches
- **WHEN** `neargpu-node-agent` starts `engine: "mistral-rs"` with a multi-rank `gang` configuration
- **THEN** it SHALL write a rank-specific `RING_CONFIG` JSON file and set `RING_CONFIG` and `MISTRALRS_NO_NCCL=1` on the `mistralrs` child process
