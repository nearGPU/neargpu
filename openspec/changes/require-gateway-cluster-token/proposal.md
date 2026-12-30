# Proposal

## Why

The Gateway checks `x-cluster-token` only while `GATEWAY_CLUSTER_TOKEN` is set. Without it, or with an empty one, `/internal/*` is open on both listeners and nothing in the log says so. Whoever can reach the Gateway can then list the fleet, connect as a standby worker, and get prompts that the Gateway hands to its workers. A tunnel publishes the public listener even while it listens on localhost.

## What Changes

- **The Gateway needs a cluster token (`crates/gateway`)**: while `GATEWAY_CLUSTER_TOKEN` is unset or blank, it doesn't start, and its error names the variable. The coordinator takes the token as a required value, so no code path is left that lets a worker in without one.
- **A token with a line break at its end works**: the Gateway removes whitespace around the token, as it already does with the header. Until now such a token refused every worker.
- **The Cloudflare wrapper says what is missing (`infra/cloudflare-gateway`)**: it answers `500` with the name of the variable, instead of starting a container that stops at once and waiting for it.
- **BREAKING** for a Gateway that runs without the token: it stops working until the token is set on the Gateway and its workers. Every setup in the documentation sets it already.
- **Non-Goals**:
  - Judging how strong a token is, or refusing the one from the quickstart.
  - Other ways to authenticate workers.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `inference-gateway`: What the Gateway needs before it starts.
- `cloud-hosting`: What the Cloudflare wrapper answers when the token is missing.

## Impact

- **Gateway (`crates/gateway`)**: `src/main.rs` and `src/coordinator.rs`, the tests that built a coordinator without a token, and a new `tests/startup.rs` that runs the real program.
- **Cloudflare wrapper (`infra/cloudflare-gateway`)**: `src/index.ts` and `src/index.test.ts`.
- **Documentation**: `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/local-development.md`, `README.md` and `AGENTS.md`.
