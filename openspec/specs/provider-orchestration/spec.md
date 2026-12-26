# provider-orchestration Specification

## Purpose
Defines a multi-provider GPU compute abstraction in Rust that spawns, inspects, and terminates ephemeral worker instances across cloud providers, open-source infrastructure stacks, and local AWS API emulation.

## Requirements

### Requirement: Unified ComputeProvider Trait
The provisioner library SHALL provide an async `ComputeProvider` trait supporting `spawn`, `status`, and `terminate` lifecycle operations with dedicated drivers for AWS EC2 (`AwsEc2Provider`), Akash Network (`AkashProvider`), OpenStack Nova/Ironic (`OpenStackProvider`), Prime Intellect (`PrimeIntellectProvider`), and RunPod (`RunPodProvider`), consuming per-provider credentials resolved from `ProviderRecord` with environment variable fallback.

#### Scenario: Spawning an AWS EC2 or emulated EC2 worker
- **WHEN** `AwsEc2Provider::spawn` is invoked with a `SpawnWorkerRequest`
- **THEN** it SHALL call `ec2:RunInstances` with base64-encoded `#!/usr/bin/env bash` cloud-init `UserData` embedding `WORKER_BOOTSTRAP_JSON`, attach management tags (`inference:managed=true`, `inference:join-token`, `inference:gateway-control-url`), and remain decodable by both real Linux `cloud-init` and `neargpu-local-reconciler`

#### Scenario: Rendering a zero-inbound-port Akash SDL manifest
- **WHEN** `AkashProvider::render_sdl` prepares a deployment manifest for an open-weights worker
- **THEN** it SHALL request GPU VRAM matching `vram_required_mb`, inject `WORKER_BOOTSTRAP_JSON` into the container environment, and expose zero public inbound ports

#### Scenario: Spawning and terminating a RunPod GPU pod
- **WHEN** `RunPodProvider::spawn` and `RunPodProvider::terminate` are invoked with per-provider credentials
- **THEN** the driver SHALL provision a GPU pod against the RunPod REST API with `WORKER_BOOTSTRAP_JSON` injected and delete the pod on termination

### Requirement: Custom TLS Trust and Credentials for Local AWS Emulation
When configured against a localhost endpoint such as `https://127.0.0.1:9297` (`aws/aws-emulator`), the AWS SDK client builder SHALL trust the emulator's generated `ca.pem` certificate, load `emulator_credentials`, and enforce path-style S3 addressing with `WhenRequired` checksum calculation.

#### Scenario: Connecting Rust AWS SDK clients to aws/aws-emulator
- **WHEN** `build_ec2_client` or `build_s3_client` is initialized with `https://127.0.0.1:9297` and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** TLS handshakes and SigV4-authenticated S3/EC2 requests SHALL succeed offline without system root store modification

### Requirement: RunPod REST v2 Driver, Tunnel-Enabled Cloud Containers, and Pinned CUDA Builds
`RunPodProvider` SHALL target the RunPod REST v2 API (`https://api.runpod.io/v2` by default) for pod creation, status, and termination, cloud container drivers SHALL set `WORKER_USE_TUNNEL=1` in container environments, and `infra/containers/worker-cuda.Dockerfile` SHALL default `WORKER_USE_TUNNEL=1` while pinning `llama.cpp` CUDA build tags via `ARG LLAMA_CPP_TAG`.

#### Scenario: Spawning and terminating a tunnel-enabled GPU pod via RunPod REST v2
- **WHEN** `RunPodProvider::spawn` and `RunPodProvider::terminate` run with default endpoint settings
- **THEN** `spawn` SHALL send a RunPod v2 `POST /pods` payload containing `image`, `gpu: { id, count: 1 }`, `disk`, and `env` with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL: "1"`, and `terminate` SHALL send `DELETE /pods/{id}`
