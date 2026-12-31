# Spec Delta

## MODIFIED Requirements

### Requirement: RunPod REST v2 Driver, Tunnel-Enabled Cloud Containers, and Pinned CUDA Builds
`RunPodProvider` SHALL target the RunPod REST v2 API (`https://api.runpod.io/v2` by default) for pod creation, status, and termination, cloud container drivers SHALL set `WORKER_USE_TUNNEL=1` in container environments, and `infra/containers/worker-cuda.Dockerfile` SHALL default `WORKER_USE_TUNNEL=1` while pinning its `llama.cpp` CUDA builds by image digest.

#### Scenario: Spawning and terminating a tunnel-enabled GPU pod via RunPod REST v2
- **WHEN** `RunPodProvider::spawn` and `RunPodProvider::terminate` run with default endpoint settings
- **THEN** `spawn` SHALL send a RunPod v2 `POST /pods` payload containing `image`, `gpu: { id, count: 1, minCudaVersion }`, `disk`, and `env` with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL: "1"`, and `terminate` SHALL send `DELETE /pods/{id}`

## ADDED Requirements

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
