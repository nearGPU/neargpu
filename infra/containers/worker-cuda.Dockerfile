# The worker for rented machines with an NVIDIA GPU: `neargpu-node-agent`, on llama.cpp's CUDA
# server image. RunPod, Akash Network, Prime Intellect and AWS EC2 can start it. No port has to be
# open: the worker reads WORKER_BOOTSTRAP_JSON (or executes `run-job`), streams the model from S3 or
# Cloudflare R2, starts `llama-server`, and dials out to the Gateway over /internal/tunnel.
#
# Each base image is named by its digest, so the same commit always builds on the same files. The
# tag before a digest only tells people what it is: Docker ignores it. For another llama.cpp, change
# the tag and the digest of both images. This prints the digest of a tag:
#
#   docker buildx imagetools inspect ghcr.io/ggml-org/llama.cpp:server-cuda-b13597
#
# If the new images need another CUDA version, change DEFAULT_MIN_CUDA_VERSION in
# crates/provisioner/src/runpod.rs as well.
ARG LLAMA_SERVER_IMAGE=ghcr.io/ggml-org/llama.cpp:server-cuda-b13597@sha256:6d5152a83933fc808dc5e89f34839ad3fb3da41372d764382dafd2cb2e23565f
ARG LLAMA_TOOLS_IMAGE=ghcr.io/ggml-org/llama.cpp:full-cuda-b13597@sha256:3dde9aad769d597160e00bdb728b68bf313461a71ffaaa4dec462d5a30e1aac4

# The compiler has the version of rust-toolchain.toml
FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS agent-builder
WORKDIR /workspace

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked --bin neargpu-node-agent

FROM ${LLAMA_TOOLS_IMAGE} AS llama-tools

FROM ${LLAMA_SERVER_IMAGE} AS runtime

COPY --from=agent-builder /workspace/target/release/neargpu-node-agent /usr/local/bin/neargpu-node-agent
COPY --from=llama-tools /app/llama-imatrix /app/llama-imatrix
COPY --from=llama-tools /app/llama-quantize /app/llama-quantize
COPY --from=llama-tools /app/llama-finetune /app/llama-finetune
# NVIDIA's license for the CUDA parts is in the base image, as /NGC-DL-CONTAINER-LICENSE
COPY LICENSE /usr/share/doc/neargpu/LICENSE

ENV LLAMA_SERVER_BIN=/app/llama-server
ENV LLAMA_IMATRIX_BIN=/app/llama-imatrix
ENV LLAMA_QUANTIZE_BIN=/app/llama-quantize
ENV LLAMA_FINETUNE_BIN=/app/llama-finetune
ENV WORKER_CACHE_DIR=/var/cache/inference-weights
ENV WORKER_USE_TUNNEL=1
RUN mkdir -p /var/cache/inference-weights

# llama.cpp's image lets its server listen on every address, and asks port 8080 for its health. Here
# only the worker talks to the server, on a port that it chooses itself.
ENV LLAMA_ARG_HOST=127.0.0.1
HEALTHCHECK NONE

# These replace the labels of the base image. The release workflow fills in the three values.
ARG VERSION=unreleased
ARG REVISION=unknown
ARG CREATED=
ARG LLAMA_SERVER_IMAGE
LABEL maintainer="nearGPU" \
  org.opencontainers.image.title="nearGPU worker for NVIDIA GPUs" \
  org.opencontainers.image.description="Serves open-weights models on a rented GPU for the nearGPU Gateway. Contains NVIDIA CUDA software under the NVIDIA Deep Learning Container License." \
  org.opencontainers.image.url="https://github.com/nearGPU/neargpu" \
  org.opencontainers.image.source="https://github.com/nearGPU/neargpu" \
  org.opencontainers.image.version="$VERSION" \
  org.opencontainers.image.revision="$REVISION" \
  org.opencontainers.image.created="$CREATED" \
  org.opencontainers.image.ref.name="" \
  org.opencontainers.image.base.name="$LLAMA_SERVER_IMAGE"

ENTRYPOINT ["/usr/local/bin/neargpu-node-agent"]
