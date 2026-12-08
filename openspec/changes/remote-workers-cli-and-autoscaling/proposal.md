# Proposal

## Why

Today, GPU workers bind `llama-server` to `127.0.0.1` and require direct HTTP reachability from the Gateway on the same host, the Gateway scales strictly `0 <-> 1` in memory without persisting active cloud worker leases or failing over across providers, and operators must issue multi-step `curl` payloads to onboard models, providers, and keys. Adding an outbound reverse WebSocket worker tunnel, `1 -> maxReplicas` autoscaling with local-first standby Mac preference and cloud failover, crash-safe lease tracking, and an `ngpu` operator CLI unlocks pooled multi-Mac + cloud-burst inference and parallel `SWE-bench` execution with zero inbound firewall ports.

## What Changes

- **Outbound Reverse WebSocket Worker Tunnel & Remote Mac Standby Mode (`crates/protocol`, `crates/node-agent`, `crates/gateway`)**:
  - Add `/internal/tunnel` WebSocket upgrade support (`ws://` and `wss://`, authenticated by `x-cluster-token`) with `20s` `Ping`/`Pong` keepalives so connections stay alive across NAT routers, Cloudflare Tunnel, and Cloudflare Containers.
  - Add `neargpu-node-agent standby` mode for remote Apple Silicon / Linux GPU machines: rests at `0 MB` GPU memory while maintaining an outbound WebSocket to the Gateway, wakes `llama-server` on `127.0.0.1` on demand when the Gateway dispatches a `spawn` command, multiplexes `/v1/*` JSON and streaming SSE responses back over the outbound socket, and stops `llama-server` on `stop` / `idleTimeoutSec`.
  - Allow ephemeral cloud GPU pods (`RunPod`, `Akash`, `Prime Intellect`, `OpenStack`, `EC2`) to also tunnel over `/internal/tunnel` (`inference_base_url = "tunnel://<worker_id>"`) so workers never need public inbound ports.
- **Local-First Failover, `1 -> maxReplicas` Autoscaling & Crash-Safe Worker Leases (`crates/gateway`, `apps/control-plane`, `packages/db`)**:
  - Extend `deployments` with `fallbackProviderIds` (`jsonb` string array) and `maxConcurrentPerWorker` (`integer`, default `4`), and add `"remote-node"` to `ProviderKind`.
  - Scale deployments horizontally from `0` up to `maxReplicas` when all active workers for a model reach `maxConcurrentPerWorker`, preferring connected idle `"remote-node"` standby machines first (`$0/hr` local Metal) and automatically bursting or failing over across `providerId` -> `fallbackProviderIds` when standby nodes are offline or busy.
  - Persist active `worker_leases` in PostgreSQL via `GET /internal/leases`, `POST /internal/leases`, and `DELETE /internal/leases/:workerId` so a restarting Gateway re-adopts live cloud instances (or reaps expired orphans) instead of stranding billed GPUs.
  - Add `GET /api/v1/keys` (redacted metadata) and `DELETE /api/v1/keys/:id` (revocation) on the Control Plane.
- **Operator CLI (`packages/cli`, `ngpu`)**:
  - Add `@neargpu/cli` (`bun run ngpu ...`) supporting operator authentication (`login` via Better Auth email or `deviceAuthorization` flow), `providers add/list`, `models push/list` (invoking `neargpu-node-agent seed-s3` + `POST /api/v1/models`), `deployments create/list`, `keys create/list/revoke`, `node join` (starting `neargpu-node-agent standby` on a secondary Mac/Linux host), and `fleet` / `usage` inspection.
- **Optional Cloudflare Containers Durable-Object Gateway Target (`infra/cloudflare-gateway`)**:
  - Provide a ready-to-deploy Cloudflare Worker + Container configuration (`scheduling_policy = "durable_object"`) pinning both `/internal/tunnel` WebSocket upgrades and `/v1/*` inference traffic to a single named `gateway.Dockerfile` instance, alongside `cloudflared` tunnel documentation.

### Non-Goals

- Speculative decoding (`ngram-mod`), LoRA adapter mounting (`--lora`), or ephemeral fine-tuning jobs (deferred to Phase 3).
- Peer-to-peer tensor parallelism splitting a single model across two Macs simultaneously (each Mac or cloud pod serves complete model replicas in the pool).
- Requiring inbound firewall ports on remote or standby GPU workers.

## Capabilities

### New Capabilities

- `operator-cli`: Operator CLI (`@neargpu/cli`, `ngpu`) for authentication, model/provider/deployment lifecycle, S3/R2 weight seeding, key management, remote Metal node join, and fleet/usage inspection.

### Modified Capabilities

- `worker-runtime`: Add standby daemon mode (`neargpu-node-agent standby`) and outbound reverse WebSocket data/control tunnel (`ws://` / `wss://` with `20s` keepalives) for zero-inbound-port remote Mac and cloud GPU workers.
- `neargpu-gateway`: Terminate `/internal/tunnel` WebSocket workers, multiplex `/v1/*` HTTP and SSE streams over worker tunnels, autoscale `1 -> maxReplicas` under concurrency load, fail over across ordered providers (local standby first -> cloud burst), and reconcile persistent worker leases.
- `control-plane`: Add `"remote-node"` provider kind, `fallbackProviderIds` and `maxConcurrentPerWorker` deployment fields, `worker_leases` internal CRUD endpoints, and API key listing/revocation routes.
- `cloud-hosting`: Add Cloudflare Containers Durable-Object WebSocket routing configuration (`infra/cloudflare-gateway/`) for always-on cloud Gateway deployments fronting remote Macs and cloud burst GPUs.

## Impact

- **Database & Control Plane**: `packages/db/src/schema.ts`, `packages/db/src/migrate.ts`, `apps/control-plane/src/app.ts`, `apps/control-plane/src/keys.ts`.
- **Rust Workspace**: `crates/protocol/src/lib.rs`, `crates/node-agent/` (new `tunnel.rs` / `standby` mode using locked `tokio-tungstenite` + `tokio-rustls`), `crates/gateway/` (new `tunnel.rs`, multi-replica + failover + lease sync in `coordinator.rs` and `proxy.rs`), `crates/provisioner/`.
- **CLI, Hosting & Docs**: New `packages/cli/` workspace package, `infra/cloudflare-gateway/`, root `package.json` (`ngpu` script), `scripts/e2e-offline.ts`, and `docs/`.
