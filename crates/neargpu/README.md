# neargpu

Umbrella Rust SDK crate for [nearGPU](https://github.com/nearGPU/neargpu), re-exporting:

- `neargpu::protocol` ([`neargpu-protocol`](https://crates.io/crates/neargpu-protocol)) — deployment topologies, speculative decoding modes, Thunderbolt `gang://` descriptors, persisted leases, and multiplexed WebSocket tunnel frames.
- `neargpu::provisioner` ([`neargpu-provisioner`](https://crates.io/crates/neargpu-provisioner)) — `ComputeProvider` trait and drivers for RunPod, AWS EC2, Akash Network, OpenStack Nova/Ironic, and Prime Intellect.

## Installing the nearGPU CLI & Runtime Binaries

- **macOS Apple Silicon (Homebrew):**
  ```bash
  brew install neargpu/tap/neargpu
  ```
- **Operator CLI (Node.js 20+ or Bun):**
  ```bash
  npm install -g neargpu
  # or: npm install -g @neargpu/cli
  ```
- **Gateway & Worker Binaries (Rust):**
  ```bash
  cargo install neargpu-gateway neargpu-node-agent
  ```

## License

Apache-2.0
