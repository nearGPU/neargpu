# nearGPU CUDA GPU Worker bundling `neargpu-node-agent` (Rust) + `llama-server` & adaptation tools (C++/CUDA)
# Compatible with RunPod, Akash Network, OpenStack Nova/Ironic, Prime Intellect, and AWS EC2 GPU instances.
ARG LLAMA_CPP_TAG=b13597

FROM rust:1-bookworm AS agent-builder
WORKDIR /workspace

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --bin neargpu-node-agent

FROM ghcr.io/ggml-org/llama.cpp:full-cuda-${LLAMA_CPP_TAG} AS llama-tools

FROM ghcr.io/ggml-org/llama.cpp:server-cuda-${LLAMA_CPP_TAG} AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*

COPY --from=agent-builder /workspace/target/release/neargpu-node-agent /usr/local/bin/neargpu-node-agent
COPY --from=llama-tools /app/llama-imatrix /app/llama-imatrix
COPY --from=llama-tools /app/llama-quantize /app/llama-quantize
COPY --from=llama-tools /app/llama-finetune /app/llama-finetune

ENV LLAMA_SERVER_BIN=/app/llama-server
ENV LLAMA_IMATRIX_BIN=/app/llama-imatrix
ENV LLAMA_QUANTIZE_BIN=/app/llama-quantize
ENV LLAMA_FINETUNE_BIN=/app/llama-finetune
ENV WORKER_CACHE_DIR=/var/cache/inference-weights
ENV WORKER_USE_TUNNEL=1
RUN mkdir -p /var/cache/inference-weights

# Zero inbound ports required: `neargpu-node-agent` reads WORKER_BOOTSTRAP_JSON (or executes `run-job`),
# streams sharded weights from S3 / Cloudflare R2, starts `llama-server` locally, and dials outbound over /internal/tunnel.
ENTRYPOINT ["/usr/local/bin/neargpu-node-agent"]
