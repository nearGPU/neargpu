# Tasks

## 1. Drivers

- [x] 1.1 Let every driver say which kind of failure a create call has met, and report the provider's message without the secrets of the order. The Gateway writes the message to its log, and clients get only the status, or EC2's error code. Test all five drivers against the local stand-in: a refusal with a message, without one and with `402`, a server error, and EC2's `InsufficientInstanceCapacity`. Test the message with a secret in it that is plain, escaped, cut off at every position or encoded, with line breaks, and with an answer that doesn't end. Update `docs/cloud-deployment.md`, verifying `bun run check` passes

## 2. Control Plane

- [x] 2.1 Store `fallbackInstanceTypes` with a deployment and return it, and add it to `DeploymentRecord`. Test a new and an existing database, a request without the list, one with 33 names and one with an empty name. Update `docs/api-reference.md`, verifying `bun run check` passes

## 3. Gateway

- [x] 3.1 Go through the instance types of a deployment at each cloud provider, with a worker ID and a join token for each order, and a check before each one whether the machine is still needed. Name every type that was tried in the reply of a failed start. Test a sold-out first type, a list that is sold out completely, `402`, a provider without a clear answer, RunPod and EC2 in one deployment, a name that appears twice, and a worker that joins in between. Update `docs/api-reference.md`, verifying `bun run check` passes
- [x] 3.2 Show the failed attempts of each model's last start and the instance type of each rented machine in `GET /internal/fleet`, and refer to `ngpu fleet` in the reply of a failed start. Test a failed start, one that worked with the second type, and the one after it. Update `docs/api-reference.md`, verifying `bun run check` passes

## 4. CLI and guide

- [x] 4.1 Add `--fallback-instance-types` to `ngpu deployments create`, and show the instance types in `ngpu deployments list` and `ngpu fleet`, and the failed attempts in `ngpu fleet`. Test the request, the refusal without `--instance-type`, control characters in a message, and the answer of an older Gateway. Update `docs/api-reference.md`, `packages/cli/README.md` and `docs/cloud-deployment.md`: how to order the list, to check the memory of every type, to combine two clouds, and to read the reasons in `ngpu fleet`. Verify `bun run check` passes

## Workflow follow-up

- Tell operators in the notes of the next release that RunPod and EC2 now work in one deployment, and users of the crates about the new error type of `spawn` and the new field of `DeploymentRecord`.
- Before the release, and only after the maintainer has agreed, start a deployment at RunPod with two names that it doesn't know, which can't rent a machine. Check that the first refusal leads to the second order, and that RunPod's messages are readable in `ngpu fleet`. Done on 2026-12-31, both are true; the last risk in `design.md` has the answers.
- Sync delta specifications to `openspec/specs/` and archive `fall-back-to-other-instance-types` once all task commits are reviewed and verified.
