# nearGPU Rust Scale-to-Zero Inference Gateway container
FROM rust:1-bookworm AS builder
WORKDIR /workspace

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --bin neargpu-gateway

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd -m -u 10001 gateway

COPY --from=builder /workspace/target/release/neargpu-gateway /usr/local/bin/neargpu-gateway

ENV GATEWAY_PUBLIC_ADDR=0.0.0.0:8080
ENV GATEWAY_INTERNAL_ADDR=0.0.0.0:8081
EXPOSE 8080 8081

USER gateway
ENTRYPOINT ["/usr/local/bin/neargpu-gateway"]
