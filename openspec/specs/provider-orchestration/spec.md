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
When configured against a localhost endpoint such as `https://127.0.0.1:9297` (`aws/aws-emulator`), the AWS SDK client builder SHALL trust the emulator's generated `ca.pem` certificate, load `emulator_credentials`, and enforce path-style S3 addressing with `WhenRequired` checksum calculation. For an endpoint whose host is neither `localhost` nor a loopback address, it SHALL use neither of the two files.

#### Scenario: Connecting Rust AWS SDK clients to aws/aws-emulator
- **WHEN** `build_ec2_client` or `build_s3_client` is initialized with `https://127.0.0.1:9297` and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** TLS handshakes and SigV4-authenticated S3/EC2 requests SHALL succeed offline without system root store modification

#### Scenario: The emulator's files beside a client for another machine
- **WHEN** a client is built for an endpoint such as `https://localhost.example.com`, and `.data/aws-emulator/9297/ca.pem` exists
- **THEN** the client SHALL NOT trust a server because of that file, and SHALL NOT sign requests with the emulator's keys

### Requirement: RunPod REST v2 Driver, Tunnel-Enabled Cloud Containers, and Pinned CUDA Builds
`RunPodProvider` SHALL target the RunPod REST v2 API (`https://api.runpod.io/v2` by default) for pod creation, status, and termination, cloud container drivers SHALL set `WORKER_USE_TUNNEL=1` in container environments, and `infra/containers/worker-cuda.Dockerfile` SHALL default `WORKER_USE_TUNNEL=1` while pinning its `llama.cpp` CUDA builds by image digest.

#### Scenario: Spawning and terminating a tunnel-enabled GPU pod via RunPod REST v2
- **WHEN** `RunPodProvider::spawn` and `RunPodProvider::terminate` run with default endpoint settings
- **THEN** `spawn` SHALL send a RunPod v2 `POST /pods` payload containing `image`, `gpu: { id, count: 1, minCudaVersion }`, `disk`, and `env` with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL: "1"`, and `terminate` SHALL send `DELETE /pods/{id}`

### Requirement: Time Limit for Provider Calls
Every request that a driver sends to a provider's API SHALL fail when no complete answer has arrived after 30 seconds.

#### Scenario: A provider accepts the connection and stays silent
- **WHEN** a provider's API accepts a request to delete a machine and never answers
- **THEN** the call SHALL fail after 30 seconds, for every driver

### Requirement: Outcome of a Deletion
`terminate` SHALL tell apart three outcomes: the provider accepted the deletion, the provider does not know the machine (HTTP status `404`, or `InvalidInstanceID.NotFound` on EC2), and the call failed.

#### Scenario: Deleting a machine twice
- **WHEN** a RunPod pod that has already been deleted is deleted again, and the API answers with status `404`
- **THEN** `terminate` SHALL report that the machine is not known, and SHALL NOT report a failure

### Requirement: Create Calls Whose Answer Is Lost
When a create call to RunPod or EC2 ends without a clear answer, because of a timeout, a broken connection or a server error, the driver SHALL repeat it up to twice with the same idempotency key, so that the provider returns the machine it has already created instead of creating a second one.

#### Scenario: The answer to a RunPod create call is lost
- **WHEN** RunPod creates a pod, but the driver receives status `502`
- **THEN** the driver SHALL send the same body with the same `Idempotency-Key` again and return the ID of the pod that exists

#### Scenario: The provider refuses the request
- **WHEN** a create call is answered with status `400`, `401` or `409`
- **THEN** the driver SHALL report the failure without repeating the call

### Requirement: Machines End With Their Worker
A RunPod pod and an EC2 instance SHALL be set up so that the provider deletes the machine, without a call from the gateway, once the worker on it has ended for good.

#### Scenario: Creating a RunPod pod
- **WHEN** the driver creates a pod
- **THEN** the payload SHALL contain `restarts` with `policy: "ON_FAILURE"`, `max: 3` and `terminateOnExit: true`

#### Scenario: Creating an EC2 instance
- **WHEN** the driver starts an instance
- **THEN** the request SHALL set the instance-initiated shutdown behavior to `terminate`, and the boot script SHALL shut the instance down when the worker has ended or could not be started

### Requirement: EC2 Login Without Storage Keys
The EC2 driver SHALL log in with the provider's AWS keys or, when it has none, with the AWS credentials of the gateway's environment. It SHALL NOT use storage keys (`s3AccessKeyId` and `s3SecretAccessKey`) for EC2.

#### Scenario: An AWS role next to R2 storage keys
- **WHEN** the gateway runs with an AWS role, and the provider has R2 storage keys but no AWS keys
- **THEN** EC2 calls SHALL be signed with the role, and the worker SHALL still receive the R2 keys for its download

#### Scenario: The local emulator with storage keys only
- **WHEN** a provider points to the local AWS emulator and has storage keys but no AWS keys
- **THEN** EC2 calls SHALL be signed with the emulator's own credentials

### Requirement: Kinds of Failed Create Calls
When a create call fails, the driver SHALL report which of three cases it is: the provider refuses the instance type, the provider refuses every order for now (HTTP status `401`, `402` or `429`), or there is no clear answer. Any other status from `400` to `499`, and `InsufficientInstanceCapacity` on EC2, SHALL count as a refusal of the instance type.

#### Scenario: RunPod has no such GPU left
- **WHEN** RunPod answers a create call with status `400`
- **THEN** the driver SHALL report that the provider refuses the instance type

#### Scenario: EC2 has no capacity for the type
- **WHEN** EC2 answers a create call with the code `InsufficientInstanceCapacity` and status `500`
- **THEN** the driver SHALL report that the provider refuses the instance type, although the status is that of a server error

#### Scenario: The credit is used up
- **WHEN** a provider answers a create call with status `402`
- **THEN** the driver SHALL report that the provider refuses every order for now

#### Scenario: The provider has an outage
- **WHEN** every attempt of a create call ends with a timeout or with status `502`
- **THEN** the driver SHALL report that there is no clear answer

### Requirement: Reasons of Refused Create Calls
When a provider refuses a create call, the driver SHALL report the status, or on EC2 the error code, and the message in which the provider explains the refusal, on one line and cut to 500 characters. If it finds no such message, it SHALL report the status alone.

#### Scenario: RunPod explains a refusal
- **WHEN** RunPod answers with status `400` and `{"title": "Bad Request", "status": 400, "detail": "no capacity"}`
- **THEN** the driver SHALL report the status `400` and the message `no capacity`

#### Scenario: A page instead of a message
- **WHEN** a provider answers with status `403` and a page of HTML
- **THEN** the driver SHALL report the status `403` alone

#### Scenario: A message with line breaks
- **WHEN** a provider's message contains line breaks or other control characters
- **THEN** the driver SHALL report it without them, so that it cannot look like several lines of the log

#### Scenario: An answer that does not end
- **WHEN** RunPod answers with status `400` and goes on sending text
- **THEN** the driver SHALL stop reading after 64 KiB and report the status alone

### Requirement: No Secrets in Reasons
A reported message SHALL NOT contain a storage key, the join token, the cluster token or a key of the provider, nor 12 or more characters in a row of one. The driver SHALL leave such a message out as a whole and say so in its place. Any run of more than 100 characters without a space SHALL be left out of a message, because it can be the encoded order.

#### Scenario: The provider repeats the order
- **WHEN** a provider refuses an order, and its message quotes the worker's settings with a storage key in them
- **THEN** the driver SHALL report the status, and that it has left the message out because it repeats a secret

#### Scenario: The provider repeats a part of a secret
- **WHEN** the message quotes the worker's settings and breaks off after the first 20 characters of the cluster token
- **THEN** the driver SHALL leave the message out in the same way

#### Scenario: The provider repeats the encoded order
- **WHEN** OpenStack's message quotes the value of `user_data`, which is the order in Base64
- **THEN** the reported message SHALL NOT contain that value

### Requirement: Provider Keys Stay With Their Provider
A driver SHALL follow a redirect of a provider's API only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the error SHALL name that server. A create call that fails this way SHALL count as one without a clear answer, and a deletion SHALL NOT count as confirmed.

#### Scenario: An order is sent on to another server
- **WHEN** a provider answers an order with status `302` or `307` and the address of another server
- **THEN** that server SHALL get no request, and so neither the provider's key nor the order with its storage keys
- **AND** the driver SHALL report that there is no clear answer, and name the other server

#### Scenario: A deletion is sent on to another server
- **WHEN** a provider answers the deletion of a machine with a redirect to another server
- **THEN** `terminate` SHALL report a failure, so that the gateway tries again

#### Scenario: A redirect within the provider's API
- **WHEN** a provider redirects `DELETE /pods/pod-1` to `/pods/pod-1/` on the same server
- **THEN** the driver SHALL follow it and delete the machine

### Requirement: CUDA Version of RunPod Hosts
The RunPod driver SHALL ask only for hosts that offer at least the CUDA version in `RUNPOD_MIN_CUDA_VERSION`. The default SHALL be `12.8`, which the published worker image needs. A blank value SHALL leave the condition out.

#### Scenario: The published worker image
- **WHEN** the driver creates a pod while `RUNPOD_MIN_CUDA_VERSION` is unset
- **THEN** the payload SHALL contain `gpu.minCudaVersion: "12.8"`

#### Scenario: An operator's own image for a newer version
- **WHEN** the driver creates a pod while `RUNPOD_MIN_CUDA_VERSION` is `13.0`
- **THEN** the payload SHALL contain `gpu.minCudaVersion: "13.0"`

#### Scenario: An image without CUDA
- **WHEN** the driver creates a pod while `RUNPOD_MIN_CUDA_VERSION` is set to a blank value
- **THEN** the payload SHALL NOT contain `minCudaVersion`

### Requirement: State of a Machine
`status` SHALL tell apart whether a machine is there, has ended for good, or is not known to the provider (HTTP status `404`, or `InvalidInstanceID.NotFound` on EC2). No other answer SHALL count as the end of a machine. A RunPod pod that is `EXITED` SHALL count as ended only if its restart policy does not start it again.

#### Scenario: An instance that has shut itself down
- **WHEN** EC2 or the local AWS emulator answers that an instance is `shutting-down` or `terminated`
- **THEN** `status` SHALL report that the machine has ended

#### Scenario: A pod between two restarts
- **WHEN** RunPod answers that a pod is `EXITED` with exit code `1`, after one of three restarts
- **THEN** `status` SHALL NOT report that the machine has ended

#### Scenario: A pod without another restart
- **WHEN** RunPod answers that a pod is `EXITED` with exit code `1` after three of three restarts, or with exit code `0`
- **THEN** `status` SHALL report that the machine has ended

#### Scenario: A pod that has been deleted
- **WHEN** RunPod answers the question about a pod with status `404`
- **THEN** `status` SHALL report that the machine is not known, and SHALL NOT report a failure

#### Scenario: An answer that says nothing about the machine
- **WHEN** a provider answers with status `500`, or with a state that its driver does not know
- **THEN** `status` SHALL NOT report the machine as ended or as not known

### Requirement: What a Provider Says About a Machine
`status` SHALL return why a machine is in its state if the provider says so: the state reason on EC2, the fault on OpenStack, and on RunPod how often the container was restarted and its last exit code. It SHALL return nothing else from the answer, because RunPod's record of a pod contains the order with its storage keys and tokens.

#### Scenario: EC2 explains why an instance has ended
- **WHEN** EC2 reports an instance as `terminated` with the state reason `Client.VolumeLimitExceeded: Volume limit exceeded`
- **THEN** `status` SHALL report that the machine has ended, and return that text

#### Scenario: OpenStack finds no host
- **WHEN** OpenStack reports a server with the status `ERROR` and the fault `No valid host was found.`
- **THEN** `status` SHALL report that the machine has ended, and return that text

#### Scenario: A container that was killed
- **WHEN** RunPod reports a pod whose container was restarted twice and has last ended with exit code `137`
- **THEN** `status` SHALL return both numbers

#### Scenario: The answer contains the order
- **WHEN** RunPod's answer contains `WORKER_BOOTSTRAP_JSON` with a storage key in it
- **THEN** neither the result of `status` nor an error SHALL contain that key
