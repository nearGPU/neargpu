# Design

## Context

See `proposal.md` for the failures. These facts shape the fixes:

- The table `worker_leases` is the only thing that survives a restart of the Gateway. One Control Plane serves one Gateway.
- A worker identifies itself with a one-time `join_token`, which is used up when it joins. It has nothing left to show when it comes back.
- Both ends of the tunnel send a ping every 20 seconds, but neither checks whether an answer arrives.
- No driver limits how long it waits for an answer. The AWS SDK limits only the time it takes to connect: in a test it was still waiting for the answer after 70 seconds.
- RunPod's API v2 restarts a container whenever it ends, unless the pod was created with other `restarts` settings. With `terminateOnExit` it deletes the pod once the container has ended and will not be restarted.
- An EC2 instance that shuts itself down is only stopped by default, not terminated.
- RunPod (`Idempotency-Key`) and EC2 (client token) return the machine that already exists when a create call is repeated with the same key.
- EC2 may answer "not found" for an instance that it has just created, because the new ID takes a while to spread through its systems.

## Goals / Non-Goals

**Goals:**

- After any single failure, every rented machine is in use, waiting for its worker within a time limit, or being deleted.
- `ngpu fleet` shows each of these machines.
- A short interruption does not cost a cold start.
- The unit tests fail when any of these fixes is taken out, and need neither a provider account nor a model.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. One way out for every cloud machine

An idle worker, a worker that never joined, one that did not return, one whose engine crashed, and a leftover found at startup all go the same way. The Gateway:

1. takes the worker out of rotation and closes its connection with code `1008`
2. asks the provider to delete the machine, and after a failure asks again after 5 seconds, then after twice as long each time, up to 5 minutes
3. removes the lease once the provider has confirmed

Each machine has a task of its own, so a slow provider holds up only itself. If the Gateway stops half way, the lease is still there and the next start carries on.

Step 1 also makes the worker end. On RunPod and EC2 the machine then disappears even if the provider keeps refusing the delete call (decision 9).

### 2. "Not found" is not always "gone"

A deletion is confirmed when the provider has accepted it, or when it does not know the machine. The second is not reliable right after the start, as EC2 shows. So the Gateway believes "not found" only for a machine that is at least five minutes old, and keeps trying until then. AWS speaks of "a few minutes"; five is our own choice.

### 3. Record a machine as soon as it exists

The Gateway chooses the worker ID and sends it along in the bootstrap payload. So it can write the lease as soon as the provider has returned the machine's ID, long before the worker joins. If the Control Plane does not take the lease, the Gateway keeps trying for as long as the machine exists.

A lease with an empty `inferenceBaseUrl` belongs to a machine whose worker has not joined. It is empty and not `null`, so that an older Gateway can still read the list.

That leaves the create call itself. If its answer gets lost, the driver repeats the call with the worker ID as the key and gets the same machine back. If the repeated calls fail as well, or if the Gateway dies during the call, nobody knows the machine. But its worker is refused and ends, and on RunPod and EC2 the machine ends with it.

_Alternative:_ write the lease before the call, and search the provider's account when the machine's ID is missing. This would also cover a Gateway that dies during the call when, in addition, the worker never starts. Rejected because every driver would need a search, for a case that takes two failures at once. A search that also deletes would be dangerous in an account that two installations share.

### 4. Only a confirmed deletion removes a lease

- Deleting a deployment empties the lease's `deploymentId` and no longer deletes the row.
- A lease whose provider cannot be resolved stays. The Gateway logs an error that names the machine, and looks again every minute.
- At startup the Gateway asks for the leases until it gets them. A request that needs a new machine triggers another try at once, and fails with a clear error if the Control Plane is still away. Without this rule the Gateway would rent a second machine next to one that it is about to find.
- Machines that were still starting when the Gateway stopped are deleted. The request they were meant for has failed by then.

### 5. The join token also proves who comes back

Every machine gets its own token, so the token can also show that a worker is the one from before. The worker sends the same hello as the first time. The Gateway finds the machine by the token and takes worker ID, model and deployment from its own records, whatever the message says. A new connection replaces the old one, because the worker may notice a break before the Gateway does.

The lease holds the token's SHA-256 hash, so this also works after a restart of the Gateway. A used token cannot register a second worker, and `POST /internal/nodes/register` still answers `401` to one.

_Alternative:_ accept the worker ID together with the cluster token. Rejected because all workers share the cluster token, and worker IDs appear in logs and in `ngpu fleet`.

### 6. Wait 60 seconds for a lost worker

While the window is open, the worker counts as a replica but gets no requests. If no other replica is connected, requests wait as they do during a cold start, and streaming clients get keepalives. When the worker returns, they go on at once. Otherwise they start a new machine, up to 60 seconds later than without the window.

A minute on an RTX 4090 at RunPod costs about 1.5 cents ($0.89 an hour on 2026-12-30). A cold start has to download the model again, and the worker image too if the new machine does not have it yet. `WORKER_RECONNECT_TIMEOUT_SEC` changes the window, and `0` switches it off.

_Alternative:_ delete the machine as soon as the connection breaks. This is simpler: the token need not be kept, and the worker needs no loop. But then every short network problem and every restart of the Gateway costs a cold start for all workers.

The window is only for connections that break without a word. A worker that ends on purpose says so first with `engineExited`, the frame that standby nodes already use, and its machine is deleted at once.

### 7. "Refused" and "try again later" are two answers

A worker may give up only when the Gateway knows that it is no longer needed. The Gateway closes with WebSocket code `1008` to refuse a worker, and with `1013` as long as it has not read the leases. Anything else, such as a closed port or an error from a proxy, is a reason to try again, after 1, 2, 4 and 8 seconds and then every 15.

### 8. A worker gives up after its idle timeout

A worker without a connection gets no requests, so by then it would have been deleted for being idle anyway. The bootstrap payload carries the value. That needs no second setting, and a Gateway that is away never costs more than the idle time the operator has chosen.

### 9. The machine ends with its worker

This is the only protection that works without the Gateway.

- **RunPod:** `restarts: { policy: "ON_FAILURE", max: 3, terminateOnExit: true }`. A worker that fails while it starts, for example because a download broke off, still gets three more tries. One that ends on purpose exits with `0`, and RunPod deletes the pod.
- **EC2:** the instance-initiated shutdown behavior is `terminate`, and the boot script shuts the instance down when the worker has ended, whatever the reason.

_Alternative:_ RunPod's `stopAt`, a fixed end time. Rejected because it would also hit a pod that is in use.

### 10. A silent connection is a broken one

Each side notes when it last received anything. The other side's pings are enough for that. After 60 seconds without any, it closes the connection and goes on as after any other break. The check runs with every ping, so it takes 60 to 80 seconds.

### 11. Storage keys stay with storage

One function builds the login for both S3 and EC2, and it falls back to the storage keys for both. The fallback moves to the S3 side. This also covers the storage keys that the Control Plane adds from another provider of the same deployment.

## Risks / Trade-offs

- **A request can wait up to 60 seconds longer when a worker is really gone,** or up to 140 when its connection went silent. That time counts towards `COLD_START_TIMEOUT_SEC`. → The window can be shortened or switched off.
- **The join token stays valid for as long as its machine exists, and on EC2 it can also be read as a tag.** Whoever has it together with the cluster token can take over the worker's connection and read its requests. → The cluster token is not in the tags, and the Gateway does not start without one.
- **Machines on OpenStack, Akash and Prime Intellect do not end by themselves.** → If the Gateway stays off, they have to be deleted by hand. The guide will say so.
- **A deletion that keeps failing is only visible in the log and in `ngpu fleet`.** Nothing sends an alert.
- **An engine that crashes on every request now costs a cold start each time.** Before, the same machine went on failing until the requests stopped.

## Migration Plan

1. Update the Control Plane. It adds the column and changes the foreign key when it starts, and it still accepts the leases of an older Gateway.
2. Update the Gateway. Leases of tunnel workers from before have no token hash, so it deletes those machines at startup, as it does today.
3. Build a new worker image. Until then workers do not come back after a broken connection, and their machines are deleted when the window ends.

If the Gateway is updated first, the older Control Plane refuses leases without an address. Machines are then recorded only when their worker joins, as before.

To go back, install the older Gateway. It reads the new leases, and it deletes all tunnel workers and all machines without a worker when it starts.
