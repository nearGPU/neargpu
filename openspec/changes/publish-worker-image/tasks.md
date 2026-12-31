# Tasks

## 1. RunPod

- [x] 1.1 Ask RunPod for hosts with at least the CUDA version in `RUNPOD_MIN_CUDA_VERSION` (default `12.8`, blank for no condition), and let the Cloudflare wrapper pass the setting on to the Gateway. Test the request with the default, with another version and with a blank value. Update `docs/api-reference.md` and `docs/cloud-deployment.md`, verifying `bun run check` passes

## 2. Worker image

- [x] 2.1 Build the worker image from fixed inputs: base images and compiler by digest, `cargo build --locked`, no `apt-get`. Replace the health check, the listen address and the labels that it inherits. Update `docs/cloud-deployment.md` with the new build arguments and the licenses in the image, verifying `docker buildx build --check` and `bun run check` pass
- [x] 2.2 Add the jobs `worker-image` and `publish-image` and the input `trial_image` to `release.yml`. Update `docs/releasing.md`, also with how to move to newer base images, and `AGENTS.md`, verifying that a dry run from a branch passes and publishes nothing, and that the job fails when the CUDA version of the image and the default of the driver differ

## 3. Gateway

- [x] 3.1 Ask for `ghcr.io/neargpu/worker-cuda:<own version>` while `WORKER_CONTAINER_IMAGE` is unset or blank. Test the image that a provider is asked for with and without the setting. Update `docs/api-reference.md` and `docs/cloud-deployment.md`, including the time limits to raise for a first start, and let the Cloudflare wrapper pass these limits on to the Gateway, verifying `bun run check` passes

## Workflow follow-up

- Publish a trial image from `main` after the maintainer has accepted NVIDIA's license and approved the run. Make the package public if it isn't, and start the image on one rented machine before the next release.
- Sync delta specifications to `openspec/specs/` and archive `publish-worker-image` once all task commits are reviewed and verified.
