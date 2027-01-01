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

### Requirement: Published Worker Image
Each release SHALL publish the CUDA worker image for `linux/amd64` as `ghcr.io/neargpu/worker-cuda:<version>`. Anyone SHALL be able to load it without a login. Once published, the image of a version SHALL NOT be replaced.

#### Scenario: Loading the image of a release
- **WHEN** version `0.3.0` has been released
- **THEN** a machine without a registry login SHALL be able to load `ghcr.io/neargpu/worker-cuda:0.3.0`

#### Scenario: The registry keeps the image private
- **WHEN** the release workflow has pushed an image that can't be loaded without a login
- **THEN** the run SHALL fail and say how to make the image public

#### Scenario: The version has an image already
- **WHEN** the tag `0.3.0` exists and holds another image than the one to be published
- **THEN** the run SHALL fail and leave the tag as it is

### Requirement: Worker Image Tested Before Publication
Every run of the release workflow, dry runs included, SHALL build the worker image and start its programs. An image SHALL be published only after a reviewer has approved it, and with the digest of the image that was tested.

#### Scenario: A dry run
- **WHEN** the release workflow runs with nothing but a version
- **THEN** it SHALL build and test the image, and publish nothing

#### Scenario: The image needs a newer CUDA version than the driver asks for
- **WHEN** a new base image needs CUDA `13.0` while the default of `RUNPOD_MIN_CUDA_VERSION` is `12.8`
- **THEN** the run SHALL fail before the approval and name both versions

### Requirement: Origin of the Worker Image
Every published worker image SHALL come with an attestation of the commit and the workflow that it was built from.

#### Scenario: Checking an image before use
- **WHEN** an operator runs `gh attestation verify oci://ghcr.io/neargpu/worker-cuda:<version> --repo nearGPU/neargpu`
- **THEN** the check SHALL succeed for a published image, and fail for an image that was built anywhere else

### Requirement: Trial Images
A dry run that is started with `trial_image` SHALL publish the worker image after the approval, and nothing else. The tag SHALL be `trial-` followed by the first 12 characters of the commit.

#### Scenario: Trying a change on a rented machine
- **WHEN** a dry run with `trial_image` has been started from `main` and approved
- **THEN** anyone SHALL be able to load the image under its trial tag, and the run SHALL NOT have created a crate, an npm package, a Git tag or a GitHub release

### Requirement: Fixed Inputs of the Worker Image
The build of the worker image SHALL name every base image by its digest, SHALL take Rust packages only in the versions and with the checksums of `Cargo.lock`, and SHALL download nothing else.

#### Scenario: Building the same commit later
- **WHEN** the image is built from the same commit again after a tag of a base image has moved
- **THEN** it SHALL contain the same base image and the same versions of all packages

### Requirement: Inherited Settings of the Worker Image
The worker image SHALL replace the settings of its base image that don't hold for a worker: the engine's default listen address, the health check, and the labels.

#### Scenario: An engine that is started without an address
- **WHEN** `llama-server` is started in the worker image without `--host`
- **THEN** it SHALL listen on `127.0.0.1` only

#### Scenario: A worker that runs as intended
- **WHEN** Docker runs the worker image
- **THEN** it SHALL NOT report the container as unhealthy because nothing answers on port `8080`

#### Scenario: Looking up what an image is
- **WHEN** somebody reads the labels of the worker image
- **THEN** they SHALL name nearGPU's repository, version and commit, and SHALL NOT name NVIDIA or `llama.cpp` as the maintainer or source
