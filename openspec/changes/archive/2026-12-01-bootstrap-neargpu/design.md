# Design

## Context

Self-hosting open-weights coding models for interactive agent harnesses (`OpenCode`, `Pi`, `fx`) requires balancing three competing constraints:
1. **Zero idle GPU spend** (`replicas = 0` when inactive, automatic wake-up without dropping client HTTP/SSE streams).
2. **Minimal cold-start & image footprint** (lean static Rust sidecars and compiled C++/Rust inference binaries for fast startup and compact container images).
3. **Multi-hosting and multi-provider portability** (running identically offline on developer hardware against `aws/aws-emulator` and in cloud deployments across Vercel, Cloudflare, AWS, Akash Network, OpenStack, and Prime Intellect).

## Goals / Non-Goals

**Goals:**
- Keep 100% of the control plane, gateway, orchestrator, and worker sidecar in **Bun (TypeScript)** and **Rust**, delegating tensor execution to native compiled C++/Rust engines (`llama-server` and `mistral.rs`).
- Abstract HTTP (`Hono`), PostgreSQL (`Drizzle` over `PGlite` offline and `Neon` in cloud), object storage (S3 API across `aws/aws-emulator`, Cloudflare R2, and AWS S3), and GPU compute (`ComputeProvider` trait).
- Support end-to-end offline verification on Apple Silicon Metal hardware using `aws/aws-emulator` on `https://127.0.0.1:9297`.

**Non-Goals:**
- Distributed multi-node training or reinforcement learning pipelines.
- Heavy runtime wrappers or Kubernetes-mandatory cluster schedulers in v0.
- Frontend operator console UI (deferred to a dedicated follow-up OpenSpec change using `@ui-sdk/react`).

## Decisions

1. **Bun + Hono + Better Auth + Drizzle (PGlite / Neon) for Control Plane**
   - *Rationale:* Hono's Web Fetch `Request -> Response` contract deploys unchanged on standalone Bun, Vercel Fluid Compute, Cloudflare Workers, and AWS containers. Using PGlite locally and Neon in cloud preserves a single PostgreSQL Drizzle schema with zero dialect drift.
2. **Rust (`axum` + `tokio`) for Data-Plane Gateway & Orchestrator**
   - *Rationale:* Holding long-lived SSE streams during cold starts, computing SHA-256 prompt-prefix hashes for KV-cache stickiness, and tracking RAII in-flight leases (`ActiveWorkerLease`) benefit from predictable, zero-GC async Rust concurrency.
3. **Outbound Worker Registration (`join_token`)**
   - *Rationale:* Every spawned `node-agent` dials outbound to the gateway's internal control endpoint using a one-time UUID `join_token`. GPU worker VMs/pods never expose public inbound ports.
4. **Concurrent 16 MiB Sharded S3 Weight Sync with Emulator Overflow**
   - *Rationale:* `aws/aws-emulator` enforces an internal ~1 GiB in-memory S3 quota (`503 ServiceUnavailable` beyond ~992 MiB). Streaming 16 MiB shards concurrently with a JSON manifest saturates S3/R2 bandwidth in production while cleanly spilling shards above 256 MiB to local overflow storage when targeting `127.0.0.1:9297` offline, allowing 4B–30B+ GGUF models to run in full offline E2E tests.

## Risks / Trade-offs

- **[In-memory gateway coordinator state]** → In v0, single-flight `Notify` locks and warm worker tables live in-process in `crates/gateway`. Multi-region gateway replicas will require swapping in a shared coordinator adapter (e.g., Cloudflare Durable Objects or Redis/Postgres advisory locks).
- **[Cold-start latency on uncached multi-ten-GB weights]** → Mitigated via concurrent shard downloads, worker ETag/manifest disk caching, and configurable harness-friendly `idle_timeout_sec` defaults (10 minutes).
