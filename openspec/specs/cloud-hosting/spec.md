# cloud-hosting Specification

## Purpose
Provides portable deployment entrypoints, environment binding adapters, and slim container build targets so the control plane, inference gateway, and GPU worker runtime deploy across Vercel, Cloudflare, and AWS without forking application logic.

## Requirements

### Requirement: Serverless Control Plane Hosting Adapters
The control plane SHALL expose a standard Fetch entrypoint for Vercel Fluid Compute and a Cloudflare Workers handler that resolves database, authentication, and internal secret bindings per request from Worker environment bindings.

#### Scenario: Handling requests with per-request Worker bindings
- **WHEN** a request arrives at the Cloudflare Workers entrypoint with `DATABASE_URL`, `BETTER_AUTH_SECRET`, and `INTERNAL_CONTROL_SECRET` provided only on the Worker `env` object
- **THEN** the control plane SHALL initialize the Neon PostgreSQL adapter and authenticate requests without relying on process-level globals

#### Scenario: Deploying the control plane to Vercel Fluid Compute
- **WHEN** the control plane is built with its Vercel configuration and `DATABASE_URL` points to Neon PostgreSQL
- **THEN** `/health`, `/api/auth/*`, `/api/v1/*`, and `/internal/*` routes SHALL execute through the same Hono request pipeline used in local Bun execution

### Requirement: Reproducible Production Container Targets
The system SHALL provide reproducible multi-stage container builds for the Bun control plane, the static Rust inference gateway, and the CUDA-enabled GPU worker bundling `neargpu-node-agent` with `llama-server`.

#### Scenario: Booting the CUDA worker container from environment bootstrap
- **WHEN** the GPU worker container starts with `WORKER_BOOTSTRAP_JSON` set in its environment
- **THEN** `neargpu-node-agent` SHALL pull weights from the configured S3 or Cloudflare R2 endpoint, start `llama-server`, and register outbound with the gateway

### Requirement: Cloudflare Containers Durable-Object Gateway Routing
The repository SHALL include a Cloudflare Worker + Container configuration (`infra/cloudflare-gateway/`) using `scheduling_policy = "durable_object"` so that all `/v1/*` HTTP/SSE requests and `/internal/tunnel` `Upgrade: websocket` worker connections route deterministically to a single named `gateway.Dockerfile` instance.

#### Scenario: Forwarding WebSocket worker upgrades and SSE inference to the same Gateway container
- **WHEN** the Cloudflare Gateway Worker receives an `Upgrade: websocket` request on `/internal/tunnel` or an HTTP request on `/v1/chat/completions`
- **THEN** it SHALL resolve the singleton Durable Object container stub by constant name and forward the request without dropping `Upgrade`, `Authorization`, or `x-cluster-token` headers

### Requirement: Missing Cluster Token on Cloudflare
While `GATEWAY_CLUSTER_TOKEN` is unset or blank, the Cloudflare Gateway Worker SHALL answer every request with HTTP `500` and an error that names the variable, and SHALL NOT start the Gateway container.

#### Scenario: A request arrives before the token is set
- **WHEN** a request for `/v1/models` arrives while `GATEWAY_CLUSTER_TOKEN` is unset
- **THEN** the Worker SHALL answer `500`, name `GATEWAY_CLUSTER_TOKEN` and leave the container stopped
