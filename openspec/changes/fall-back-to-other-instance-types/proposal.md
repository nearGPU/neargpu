# Proposal

## Why

A deployment names exactly one instance type for rented machines: a GPU at RunPod, a machine type at EC2. When the provider has none left, the request fails, even if a similar one is free. That happened in the first test on rented machines. RunPod refused the very first order, although its own list had shown that GPU as free 90 seconds before.

The error doesn't tell the operator what to do about it. RunPod answers `400` both when a GPU is sold out and when a request is wrong, and only the text of its answer tells the two apart. The driver throws that text away.

## What Changes

- **A deployment can name more instance types,** in the order in which the operator prefers them: `--instance-type` comes first, then `--fallback-instance-types <type1,type2>`. This follows `--provider` and `--fallback-providers`.
- **The Gateway goes through them.** When a provider refuses one type, the Gateway orders the next one there. After the last one, it goes on to the next provider, as it does today. It does so at once if no other type would help, for example because the credit is used up, or if the provider gives no clear answer.
- **RunPod and EC2 can stand in for each other in one deployment.** Today they can't, because both get the same type and each has its own names. Now the list can hold names of both, and each provider refuses those that it doesn't know.
- **The operator learns why a start has failed.** `ngpu fleet` and the Gateway's log show which types were tried and what the provider said to each. The drivers keep secrets out of these messages, because a provider can repeat the order in its answer, and the order contains storage keys and tokens.
- **Clients learn which types were tried and with which status they were refused.** They don't get the provider's own words, which can be about the account.
- **`ngpu fleet` shows the instance type of each rented machine,** because the deployment alone no longer tells.
- **BREAKING for programs that use the Rust crates:** `ComputeProvider::spawn` returns an error type of its own, and `DeploymentRecord` has a new field.

**Non-goals**:

- Waiting for a type that is sold out. If nothing in the list is available, the request fails, and the next one starts at the top again.
- Choosing by price, stock or memory. nearGPU knows none of them, so the operator's order decides. Every type in the list has to have enough memory for the model.
- Moving a running model to a cheaper type once that is free again.
- Machines that a provider accepts and then can't deliver, as OpenStack does when it finds no host. The Gateway still waits for them until `WORKER_JOIN_TIMEOUT_SEC` is over.
- Changing a deployment in place. It still has to be deleted and created again.
- Several GPUs in one machine, RunPod's Community Cloud, or a choice of regions.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `provider-orchestration`: Tell an order that was refused from one without a clear answer, and report what the provider says without the secrets of the order.
- `control-plane`: Store the further instance types of a deployment and return them to the Gateway.
- `inference-gateway`: Go through the instance types of a deployment, and explain a failed start to the client and to the operator.
- `operator-cli`: Create deployments with several instance types, and show failed attempts and the types of rented machines.

## Impact

- **Drivers**: all five in `crates/provisioner`, and the trait `ComputeProvider`.
- **Control Plane**: `apps/control-plane/src/app.ts` and `packages/db`. The database gets one more column, which is an empty list for existing deployments.
- **Protocol**: `DeploymentRecord` in `crates/protocol`. An older Gateway ignores the new field and orders the first type, as before.
- **Gateway**: `crates/gateway/src/coordinator.rs`, and the route `GET /internal/fleet`.
- **CLI**: `packages/cli/src/cli.ts`.
- **Docs**: `docs/api-reference.md`, `docs/cloud-deployment.md` and `packages/cli/README.md`.
- No new setting, dependency or stored secret, and the RunPod key needs no further permission.
