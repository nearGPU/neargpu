# Proposal

## Why

Running open-weights coding and reasoning models privately across heterogeneous GPU infrastructure typically requires complex container clusters, heavy runtime stacks, or vendor-locked inference services. We need a lightweight, scale-to-zero private GPU inference platform (nearGPU) that dynamically provisions ephemeral GPU workers across multiple compute providers (including full offline AWS API emulation on developer machines) and serves open-source coding agent harnesses seamlessly.

## What Changes

- Introduce a multi-workspace repository combining **Bun** (TypeScript control plane and database schema) and **Rust** (gateway, multi-provider orchestrator, local emulator reconciler, and GPU worker node agent) with install-time dependency scanning.
- Introduce a portable **Control Plane** built on **Hono**, **Better Auth**, and **Drizzle ORM** supporting embedded **PGlite** PostgreSQL offline and **Neon** serverless PostgreSQL in cloud deployments (Vercel, Cloudflare, AWS).
- Introduce a **Multi-Provider Compute Orchestrator** in Rust targeting **AWS EC2** (and offline **`aws/aws-emulator`**), **Akash Network**, **OpenStack Nova/Ironic**, and **Prime Intellect** / **RunPod** GPU pods.
- Introduce a **Native Worker Runtime** (`node-agent`) that streams sharded model weights from S3-compatible storage (`aws/aws-emulator` S3, Cloudflare R2, AWS S3) and launches **`llama.cpp` (`llama-server`)** or **`mistral.rs`** with outbound gateway registration.
- Introduce a **Scale-to-Zero Inference Gateway** in Rust exposing `/v1/chat/completions`, `/v1/messages`, and `/v1/models` with single-flight cold-start SSE keepalives, prefix-hash sticky KV-cache routing, automatic idle scale-down, and ready-to-use configurations for **OpenCode**, **Pi**, and **`fx`**.

## Capabilities

### New Capabilities
- `control-plane`: Portable Hono HTTP control plane with Better Auth user/organization/device authentication, scoped SHA-256 `ngpu_sk_` harness API keys, model/deployment catalog, usage ledger, and PGlite/Neon PostgreSQL adapter.
- `provider-orchestration`: Pluggable Rust `ComputeProvider` abstraction managing ephemeral GPU worker lifecycles across AWS EC2, local `aws/aws-emulator`, Akash Network, OpenStack Nova/Ironic, and Prime Intellect.
- `worker-runtime`: Static Rust `node-agent` sidecar performing concurrent sharded S3 weight synchronization, launching native inference engines (`llama-server` and `mistral.rs`), and bridging local emulated EC2 instances to local GPU workers.
- `neargpu-gateway`: Rust scale-to-zero HTTP/SSE data plane providing API key verification caching, single-flight cold-start holding with SSE keepalives, prefix-aware sticky routing, and idle worker termination for open-source coding harnesses.

### Modified Capabilities

## Impact

- Workspace configuration: `package.json`, `bunfig.toml`, `tsconfig.json`, `Cargo.toml`, `crates/protocol`
- Control plane & persistence: `packages/db`, `apps/control-plane`
- Infrastructure & providers: `infra/aws-emulator`, `crates/provisioner`
- Worker & local emulation loop: `crates/node-agent`, `crates/local-reconciler`
- Data plane, harness configs & E2E verification: `crates/gateway`, `opencode.json`, `configs/`, `scripts/e2e-offline.ts`
