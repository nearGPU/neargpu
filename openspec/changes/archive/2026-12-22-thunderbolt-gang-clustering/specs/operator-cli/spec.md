# Spec Delta

## ADDED Requirements

### Requirement: CLI Thunderbolt Gang Join Flags and Fleet Interconnect Inspection
The `ngpu` CLI SHALL accept optional `--peer-addr <ip>` and `--rdma-device <iface>` flags on `ngpu node join` (forwarding them to `neargpu-node-agent standby`), accept `--engine mlx` on `ngpu models push`, and display standby `peerAddr` and RDMA capability in `ngpu fleet` output.

#### Scenario: Joining a Thunderbolt-bridged Mac and inspecting fleet interconnect status
- **WHEN** an operator runs `ngpu node join --node-id mac-studio-0 --vram-mb 65536 --peer-addr 169.254.10.1 --rdma-device rdma_en2` and inspects `ngpu fleet`
- **THEN** `ngpu node join` SHALL pass `--peer-addr 169.254.10.1 --rdma-device rdma_en2` to `neargpu-node-agent standby` and `ngpu fleet` SHALL report the node's peer address and RDMA status
