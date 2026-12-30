# Proposal

## Why

RunPod and AWS EC2 work as long as nothing goes wrong. When something does, a rented machine can keep running with nobody left to stop it. Tests with the real Gateway, Control Plane and worker against stand-ins for the providers' APIs found twelve ways to get there. They have four causes:

1. **A failed delete is not repeated.** After one error from the provider the Gateway forgets the machine. A provider that does not answer also holds up the deletion of all other machines.
2. **Machines are missing from the record.** A lease is only written when a worker joins. So nobody knows a machine that was starting when the Gateway stopped, or one whose create call succeeded but whose answer got lost. A lease also disappears when its deployment is deleted, or when the provider's credentials cannot be read. And when the Control Plane is away while the Gateway starts, nobody looks at the leases until the next restart.
3. **A worker that loses its connection is forgotten, and its machine with it.** This includes every worker whose Gateway is stopped on purpose. RunPod then restarts the container again and again, and the next request starts a second machine.
4. **A worker that cannot answer stays in use.** The Gateway does not notice that its engine has crashed or that the whole machine has frozen. While requests keep coming, they all fail, and the machine never counts as idle.

Separately, the AWS driver logs in to EC2 with the storage keys when a provider has no AWS keys. A setup that the guide describes, an AWS role next to R2 storage keys, therefore cannot start a machine.

This has to be fixed before the first deployment on a paid machine.

## What Changes

- **Delete until the provider confirms.** A failed delete is repeated, each machine is handled on its own, and every call to a provider has a time limit.
- **Record a machine from its creation to its deletion.** Nothing else removes a lease. At startup the Gateway asks for the leases until it gets them.
- **Give a worker that lost its connection 60 seconds to come back** (`WORKER_RECONNECT_TIMEOUT_SEC`) with its model still loaded, also after a restart of the Gateway. Requests wait for it in the meantime. After that its machine is deleted.
- **Let a machine end by itself once its worker has ended**, on RunPod and EC2. A worker ends when its engine crashes, when the Gateway refuses it, and when it has had no connection for as long as its idle timeout. So a Gateway that is switched off leaves nothing running there once the idle timeout has passed.
- **Notice a connection that has gone silent**, after 60 seconds.
- **Repeat a create call whose answer got lost**, without paying for a second machine.
- **Show every cloud machine with its state in `ngpu fleet`**, also while it is starting and while its deletion fails.
- **BREAKING: EC2 no longer logs in with storage keys.** It uses the provider's AWS keys, or else the role that the Gateway runs with. If a provider's storage keys were meant for EC2 too, they have to be registered as AWS keys as well.

**Non-goals**:

- The faults of the OpenStack, Akash and Prime Intellect drivers. All providers get the shared parts, but machines on these three do not end by themselves.
- Searching a provider's account for machines without a lease.
- Noticing a standby Mac that has fallen asleep.
- More than one Gateway on one Control Plane.
- New defaults for the time a machine may take to start, and the provider's own reason in the message of a failed start.
- Finishing a reply that was under way when the connection broke. It ends with an error, as before.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `inference-gateway`: Delete cloud machines until it is confirmed, keep their leases until then, take back workers that lost their connection, and list every cloud machine with its state.
- `worker-runtime`: Reconnect with the engine still loaded, report an engine that has stopped, and end when nobody needs the worker any more.
- `provider-orchestration`: Limit and safely repeat provider calls, let machines end with their worker, and keep storage keys out of the EC2 login.
- `control-plane`: Accept a lease before the worker has joined, and keep it when its deployment is deleted.
- `operator-cli`: Show the state of each cloud machine in `ngpu fleet`.

## Impact

- **Gateway**: `crates/gateway/src/coordinator.rs`, `tunnel.rs` and `main.rs`, with the new setting `WORKER_RECONNECT_TIMEOUT_SEC`.
- **Worker**: `crates/node-agent/src/tunnel.rs` and `main.rs`. An older worker still runs with the new Gateway, but it does not come back after a broken connection.
- **Protocol**: the bootstrap payload gets `workerId` and `idleTimeoutSec`. Older workers ignore both.
- **Drivers**: `crates/provisioner/src/`.
- **Control Plane and database**: `apps/control-plane/src/app.ts` and `packages/db/src/`. The table `worker_leases` gets the column `join_token_hash`, and its rows outlive their deployment.
- **CLI**: `packages/cli/src/cli.ts`.
- **Docs**: `docs/api-reference.md`, `docs/cloud-deployment.md` and `docs/developer-guide.md`.
