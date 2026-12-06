# Spec Delta

## MODIFIED Requirements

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
