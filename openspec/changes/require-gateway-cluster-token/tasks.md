# Tasks

## 1. Cluster token of the Gateway

- [ ] 1.1 Require `GATEWAY_CLUSTER_TOKEN` in `crates/gateway` (`src/main.rs`, `src/coordinator.rs`) and in `infra/cloudflare-gateway/src/index.ts`, add tests that run the real program in `crates/gateway/tests/startup.rs` and one for the wrapper, and document it in `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/local-development.md`, `README.md` and `AGENTS.md`, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `require-gateway-cluster-token` once all atomic task commits are reviewed and verified.
