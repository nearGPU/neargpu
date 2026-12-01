# provider-orchestration Specification

## Purpose
Defines a multi-provider GPU compute abstraction in Rust that spawns, inspects, and terminates ephemeral worker instances across cloud providers, open-source infrastructure stacks, and local AWS API emulation.

## Requirements

### Requirement: Unified ComputeProvider Trait
The provisioner library SHALL provide an async `ComputeProvider` trait supporting `spawn`, `status`, and `terminate` lifecycle operations with implementations for AWS EC2 (`AwsEc2Provider`), Akash Network (`AkashProvider`), OpenStack Nova/Ironic (`OpenStackProvider`), and Prime Intellect (`PrimeIntellectProvider`).

#### Scenario: Spawning an AWS EC2 or emulated EC2 worker
- **WHEN** `AwsEc2Provider::spawn` is invoked with a `SpawnWorkerRequest`
- **THEN** it SHALL call `ec2:RunInstances` with base64-encoded `WorkerBootstrapPayload` user data and management tags (`inference:managed=true`, `inference:join-token`, `inference:gateway-control-url`) and return the resulting instance ID

#### Scenario: Rendering a zero-inbound-port Akash SDL manifest
- **WHEN** `AkashProvider::render_sdl` prepares a deployment manifest for an open-weights worker
- **THEN** it SHALL request GPU VRAM matching `vram_required_mb`, inject `WORKER_BOOTSTRAP_JSON` into the container environment, and expose zero public inbound ports

### Requirement: Custom TLS Trust and Credentials for Local AWS Emulation
When configured against a localhost endpoint such as `https://127.0.0.1:9297` (`aws/aws-emulator`), the AWS SDK client builder SHALL trust the emulator's generated `ca.pem` certificate, load `emulator_credentials`, and enforce path-style S3 addressing with `WhenRequired` checksum calculation.

#### Scenario: Connecting Rust AWS SDK clients to aws/aws-emulator
- **WHEN** `build_ec2_client` or `build_s3_client` is initialized with `https://127.0.0.1:9297` and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** TLS handshakes and SigV4-authenticated S3/EC2 requests SHALL succeed offline without system root store modification
