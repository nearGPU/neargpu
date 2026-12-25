# Spec Delta

## ADDED Requirements

### Requirement: RunPod REST v2 Driver, Tunnel-Enabled Cloud Containers, and Pinned CUDA Builds
`RunPodProvider` SHALL target the RunPod REST v2 API (`https://api.runpod.io/v2` by default) for pod creation, status, and termination, cloud container drivers SHALL set `WORKER_USE_TUNNEL=1` in container environments, and `infra/containers/worker-cuda.Dockerfile` SHALL default `WORKER_USE_TUNNEL=1` while pinning `llama.cpp` CUDA build tags via `ARG LLAMA_CPP_TAG`.

#### Scenario: Spawning and terminating a tunnel-enabled GPU pod via RunPod REST v2
- **WHEN** `RunPodProvider::spawn` and `RunPodProvider::terminate` run with default endpoint settings
- **THEN** `spawn` SHALL send a RunPod v2 `POST /pods` payload containing `image`, `gpu: { id, count: 1 }`, `disk`, and `env` with `WORKER_BOOTSTRAP_JSON` and `WORKER_USE_TUNNEL: "1"`, and `terminate` SHALL send `DELETE /pods/{id}`
