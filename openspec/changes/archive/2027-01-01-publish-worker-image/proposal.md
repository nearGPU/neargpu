# Proposal

## Why

A cloud machine runs the worker from a container image, and nobody can load the one that the Gateway asks for by default. `ghcr.io/neargpu/node-agent:latest` is not public. So before the first request, every operator has to build an image themselves, push it to a registry and make it public, because no driver sends a registry login. The image is a download of 2.7 GB and has to be built for Linux on x86, which an Apple Silicon Mac can only emulate.

The image also needs a host that offers CUDA 12.8. RunPod can be asked for such hosts, but the driver doesn't do it. On a host that is too old the container can't start, and the request fails after `WORKER_JOIN_TIMEOUT_SEC`.

Both stand in the way of the first test on a rented machine. That test should run the same image that operators will get.

## What Changes

- **Publish the worker image with every release,** as `ghcr.io/neargpu/worker-cuda:<version>` for `linux/amd64`. Anyone can load it without a login.
- **Use it by default.** A Gateway asks for the image of its own version, unless `WORKER_CONTAINER_IMAGE` names another one.
- **Ask RunPod for hosts that can run it.** The new setting `RUNPOD_MIN_CUDA_VERSION` is `12.8` by default. Operators with an image of their own can change it or leave it blank.
- **Build it from fixed inputs.** The base images and the compiler are pinned by digest, and the Rust packages by `Cargo.lock`. The image also drops three things that it inherits from the `llama.cpp` image and that are wrong for a worker: a health check, an open listen address, and labels that describe another project.
- **Test it before anyone can load it.** Every run of the release workflow builds the image and starts its programs, dry runs too. After the approval, the workflow publishes the image that was tested, with proof of the commit and the workflow it comes from.
- **Allow a trial image before a release.** A dry run with the new input `trial_image` publishes the image alone, named after its commit. It needs the same approval.
- **BREAKING for operators who build their own image:** the build argument `LLAMA_CPP_TAG` is replaced by `LLAMA_SERVER_IMAGE` and `LLAMA_TOOLS_IMAGE`, which name the two base images in full.

**Non-goals**:

- Published images for the Gateway and the Control Plane.
- An image for ARM or for AMD GPUs, or a smaller one.
- A `latest` tag.
- Registry logins. An operator's own image still has to be public.
- A CUDA condition at the other providers. On EC2 and OpenStack, the machine image that the operator chooses decides about it.
- New default time limits, and RunPod's own reason in the message of a failed start. The first test on a rented machine has to show what is needed.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `cloud-hosting`: Publish the CUDA worker image with each release, from fixed inputs, tested, with proof of its origin, and as a trial image on request.
- `provider-orchestration`: Ask RunPod only for hosts with a sufficient CUDA version, and pin the `llama.cpp` builds by digest.
- `inference-gateway`: Start cloud machines with the published image of the Gateway's own version by default.

## Impact

- **Worker image**: `infra/containers/worker-cuda.Dockerfile`.
- **Release**: `.github/workflows/release.yml` gets the input `trial_image`, a job that builds and tests the image, and a job that publishes it after the approval. No new secret is stored.
- **Driver**: `crates/provisioner/src/runpod.rs`. The public types of the library stay as they are.
- **Gateway**: the default image in `crates/gateway/src/coordinator.rs`.
- **Cloudflare wrapper**: `infra/cloudflare-gateway/src/index.ts` passes the new setting on, and the two time limits that the guide says to raise for a first start.
- **License**: the image contains NVIDIA's CUDA libraries. Their license allows this, on conditions that the publisher has to accept: see decision 7 in `design.md`. nearGPU's own license doesn't change.
- **Docs**: `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/releasing.md` and `AGENTS.md`.
