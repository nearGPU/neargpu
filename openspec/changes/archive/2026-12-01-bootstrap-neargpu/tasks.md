# Tasks

## 1. Workspace & Protocol Foundation

- [x] 1.1 Initialize Bun and Cargo workspaces with install-time security scanner configuration (`package.json`, `bunfig.toml`, `tsconfig.json`, `Cargo.toml`) and shared wire types in `crates/protocol`

## 2. Portable Control Plane & Persistence

- [x] 2.1 Implement Drizzle PostgreSQL schema and PGlite/Neon adapter (`packages/db`) plus portable Hono Control Plane with Better Auth, scoped `ngpu_sk_` API keys, catalog/usage routes, and offline tests (`apps/control-plane`)

## 3. Multi-Provider GPU Provisioner & Local AWS Emulator

- [x] 3.1 Add `infra/aws-emulator` container configuration and implement `crates/provisioner` (`ComputeProvider` trait, custom CA/credential AWS SDK loader, `AwsEc2Provider`, `AkashProvider`, `OpenStackProvider`, and `PrimeIntellectProvider`)

## 4. Native Worker Runtime & Local EC2 Reconciler

- [x] 4.1 Implement `crates/node-agent` (concurrent sharded S3 weight sync + `llama-server` and `mistral.rs` engine backends) and `crates/local-reconciler` (offline `aws/aws-emulator` EC2 watcher with orphan cleanup)

## 5. Scale-to-Zero Gateway, Harness Configs & Offline E2E Suite

- [x] 5.1 Implement `crates/gateway` (cached auth, single-flight cold-start SSE keepalive proxy, sticky prefix routing, idle reaper), add `OpenCode` / `Pi` / `fx` configs, and verify with `scripts/e2e-offline.ts`
