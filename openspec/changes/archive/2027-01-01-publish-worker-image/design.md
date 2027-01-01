# Design

## Context

See `proposal.md` for the reasons. These facts shape the approach:

- The worker image is `llama.cpp`'s CUDA server image, plus our worker and three tools for quantizing and fine-tuning. Nearly all of its 2.7 GB (4.5 GB unpacked) is the base image.
- The base image declares which hosts may start it, and NVIDIA's container runtime enforces that: a host with CUDA 12.8 or later, or a professional card with one of five older driver branches (470, 535, 550, 560, 565).
- `WORKER_CONTAINER_IMAGE` holds for the whole Gateway, not for one provider or deployment.
- In the release workflow, one approval starts all jobs that wait for the environment `release` at that moment. GitHub lets them wait for up to 30 days. Only `main` may deploy to this environment.
- GitHub's Linux runner has 16 GB of memory and, by its documentation, 14 GB of disk. It has no GPU. Compiling the worker takes about 9 GB of memory, because it pulls in the AWS EC2 library.
- According to GitHub's documentation, a new package in its registry is private until a person makes it public. That can't be undone.

## Goals / Non-Goals

**Goals:**

- An operator who rents a GPU doesn't have to build, publish or name an image.
- What is published is what was tested, and nothing is published without an approval.
- No token is stored for it, and the workflow needs no tool or action that it doesn't have already.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Keep building on `llama.cpp`'s image

The image stays what `worker-cuda.Dockerfile` describes today, with every start needing just one download.

_Alternative:_ let the provider start `llama.cpp`'s own public image, and load our worker into it at each start. We would then publish only a few megabytes, and nothing of NVIDIA's. Rejected because every driver would need its own way to do this, each start would depend on a second download on a machine that already costs money, and the three tools would be missing.

### 2. A new name, one image per version, no `latest`

The image is called `worker-cuda`, like its Dockerfile. A Gateway asks for the image of its own version. So both always come from the same release, and nothing that is published later changes a running setup, as `latest` would. A published version is never replaced: if the tag already holds another image, the workflow stops.

The old default name, `node-agent`, stays unpublished. Otherwise Gateways of version 0.1.0, which can lose track of rented machines, would suddenly be able to start them.

A Gateway that is built from `main` asks for the image of the last release. That works, because an older worker runs with a newer Gateway. Only 0.2.0 has no image, so until the next release such a Gateway needs `WORKER_CONTAINER_IMAGE`.

### 3. The CUDA version is a setting, read by the RunPod driver

The version follows from the image, and the image is a setting of the whole Gateway. So this is one too. The driver reads it itself, as the EC2 and OpenStack drivers do with `AWS_GPU_WORKER_AMI` and `OS_GPU_IMAGE_ID`.

A constant alone wouldn't do: an operator's own image may need another version, or none at all if it is for AMD GPUs.

_Alternatives:_

- A new field in `SpawnWorkerRequest`. It would break programs that use the published library, for a value that one driver reads.
- Reading the version from the image before each start. That is one more request that can fail.

The release workflow compares the default with what the image declares. So an update of `llama.cpp` can't raise one and forget the other.

### 4. Fixed inputs

Both base images and the compiler are named by digest, like the actions in the workflow, and `cargo build` gets `--locked`. The step that installs `ca-certificates` goes: the base image has them, and it was the only step whose result depended on the day.

The build arguments become `LLAMA_SERVER_IMAGE` and `LLAMA_TOOLS_IMAGE`, two complete names with tag and digest. Keeping `LLAMA_CPP_TAG` next to the digests would be a trap: Docker ignores the tag when there is a digest, so changing the tag alone would do nothing.

Inside the image's build, `cargo` downloads its packages without the firewall that the other jobs use. `Cargo.lock` fixes the checksum of each package, and the job `check` fetches the same ones through the firewall in the same run. If the firewall refuses one, nothing is published.

_Alternative:_ install the firewall in the Dockerfile. Rejected because old versions of it stop working after a while, and then nobody could build an older commit.

### 5. Build and test before the approval, copy after it

Two jobs are added to `release.yml`:

- **`worker-image`** runs every time. It builds the image, starts the worker, `llama-server` and the three tools in it, compares the CUDA versions, and stores the image as a file of the run. It has no right to publish.
- **`publish-image`** waits for the approval together with the other jobs that publish. It copies the file to the registry without changing its digest, attests the digest, and then loads the image's manifest without a login. It runs nothing from the image or from our dependencies.

The file is kept for 30 days, as long as GitHub lets the run wait. After a plain dry run it is deleted after one day. If publishing the image fails after the crates are out, the failed job can be run again. The Git tag and the GitHub release wait for it.

_Alternatives:_

- Build after the approval. The reviewer would approve something that doesn't exist yet, and the build scripts of all dependencies would run next to a token that can publish.
- Push the image under a temporary name before the approval. That is publishing.
- Build it on a Mac and push it by hand. It would be compiled under emulation, and needs a token that may write packages.

### 6. A trial image comes from the same workflow

The first start on a rented machine should come before a release, because a crate can't be taken back. With `trial_image`, a dry run also starts `publish-image` after the approval, with the tag `trial-<commit>`. It goes through the same tests and leaves everything else alone. The run's summary shows the name to put into `WORKER_CONTAINER_IMAGE`. A trial image can be deleted afterwards.

This also settles the visibility of the new package before a release depends on it.

_Alternative:_ a workflow of its own. Rejected because there would be two places that can publish, with the same steps in both.

### 7. NVIDIA's license

The base image contains NVIDIA's CUDA container, and the NVIDIA Deep Learning Container License lies in it as `/NGC-DL-CONTAINER-LICENSE`. It allows passing the container on inside an image that adds a main function of its own (section 1c). `llama.cpp` publishes its images the same way. Whoever publishes accepts these conditions:

| Condition                                                                            | What we do                                                                                              |
| :----------------------------------------------------------------------------------- | :------------------------------------------------------------------------------------------------------ |
| Pass it on under terms that protect NVIDIA at least as well (2c)                     | The guide says that NVIDIA's license applies to its parts. The license file stays in the image.         |
| Don't let it become subject to an open source license (4g)                           | Apache 2.0 covers nearGPU's own parts only, and the image gets no label that names one license for all. |
| Don't suggest that NVIDIA supports or endorses it (4d)                               | The label that names NVIDIA as the maintainer is replaced.                                              |
| Tell NVIDIA about any use against the license that we know of or suspect (2d)        | A duty of the publisher.                                                                                |
| Cover NVIDIA's costs from use against the license or in safety-critical systems (4i) | A duty of the publisher.                                                                                |

The maintainer has to accept them before the first image is published. The other parts of the base image, such as Ubuntu's packages and `llama.cpp` itself, keep their own licenses.

## Risks / Trade-offs

- **The build may not fit on GitHub's runner.** We estimate 17 GB of disk: 7 GB for the unpacked base images, 4 GB for the same images packed, 3 GB for the finished file, and the rest for the compiler and its output. → The job first deletes preinstalled tools that it doesn't need. A dry run shows whether that is enough, before anything is published.
- **The first published image will probably be private.** → The job notices it and fails with the steps to make it public. After that, the job is run again.
- **The tests in the workflow run without a GPU.** They show that the programs start, not that a model runs on CUDA. → That is what the trial image is for.
- **The first start on a machine may take longer than the Gateway waits.** The image is 2.7 GB, the model comes on top, and `WORKER_JOIN_TIMEOUT_SEC` is 180 seconds. → The guide says which limits to raise. The first test shows which defaults are right.
- **The condition leaves out some hosts that could run the image,** namely those with a professional card and an older driver. That can mean fewer machines to choose from. → `RUNPOD_MIN_CUDA_VERSION` can be lowered. We haven't tested the image on such a host.
- **Pinned base images get no security fixes by themselves.** That is already so today with the pinned `llama.cpp` tag. → The release guide gets a step for moving to newer base images.
- **Cloud starts now depend on GitHub's registry by default.** → `WORKER_CONTAINER_IMAGE` can name a copy in another one.
- **The license texts of the Rust libraries are not in the image.** They are missing in the macOS archive as well. That is a gap of its own, and not part of this change.

## Migration Plan

1. Land the change on `main`. Operators who set `WORKER_CONTAINER_IMAGE` keep their image. On RunPod, those whose image needs another CUDA version than 12.8 set `RUNPOD_MIN_CUDA_VERSION`.
2. Publish a trial image from `main`, and make the package public if it isn't.
3. Start the trial image on one rented machine.
4. The next release publishes the first image under a version.

To go back, set `WORKER_CONTAINER_IMAGE` to the image of an earlier version, or to your own.
