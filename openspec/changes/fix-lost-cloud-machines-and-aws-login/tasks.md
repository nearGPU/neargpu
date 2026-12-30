# Tasks

## 1. Provider drivers

- [x] 1.1 Log in to EC2 with the provider's AWS keys or the Gateway's own AWS credentials, never with storage keys, and keep the storage keys for S3. Test a provider with storage keys only, one with both kinds, and one on the local emulator. Update `docs/cloud-deployment.md`, verifying `bun run check` passes
- [ ] 1.2 Limit every provider call to 30 seconds, and let `terminate` report "not known" as an outcome of its own. Test each driver against a local server that never answers and one that answers `404`, verifying `bun run check` passes
- [ ] 1.3 Create RunPod pods with `restarts` and EC2 instances with the shutdown behavior `terminate`, and let the EC2 boot script shut the instance down once the worker has ended. Test both requests, and run the boot script with stand-ins for `docker` and `shutdown`. Update `docs/cloud-deployment.md`, verifying `bun run check` passes

## 2. Records

- [ ] 2.1 Accept leases without an address and with a `joinTokenHash` in the Control Plane, and keep them when their deployment is deleted. Test the migration on a database with the old foreign key. Update `docs/api-reference.md`, verifying `bun run check` passes
- [ ] 2.2 Let the Gateway choose the worker ID, take worker ID, model and deployment from its own records when a worker joins, write the lease right after the machine was created, and repeat a create call whose answer got lost with the same key. Test a worker that joins before the create call has returned, a Control Plane that refuses the first lease, and a lost answer, verifying `bun run check` passes

## 3. Deletion

- [ ] 3.1 Send every cloud machine that is no longer needed through one path that repeats the deletion until the provider confirms it, in a task per machine. Test a failed first attempt after the idle timeout and after a missed join, a provider that does not answer while another machine becomes idle, and "not found" for a new and for an old machine, verifying `bun run check` passes
- [ ] 3.2 Read the leases at startup until the Control Plane answers, start no cloud machine before that, and keep leases whose provider cannot be resolved. Test a Control Plane that comes back late, unreadable credentials, a deleted deployment, and a machine that was still starting. Update `docs/developer-guide.md`, verifying `bun run check` passes
- [ ] 3.3 List every cloud machine with its state and its last deletion error in `GET /internal/fleet` and `ngpu fleet`. Update `docs/api-reference.md`, verifying `bun run check` passes

## 4. Reconnecting

- [ ] 4.1 Keep the machine of a worker that lost its tunnel for `WORKER_RECONNECT_TIMEOUT_SEC`, let requests wait for it, take it back by its join token, also after a restart of the Gateway, treat 60 seconds of silence as a broken tunnel, and delete the machine at once on `engineExited`. Test every scenario on the reconnection window, returning workers, silent tunnels and reported ends. Update `docs/api-reference.md` and `docs/cloud-deployment.md`, verifying `bun run check` passes
- [ ] 4.2 Let a worker in tunnel mode reconnect with its engine loaded, report an engine that has exited, and end when it is refused or its idle timeout has passed without a connection. Test it against a Gateway that restarts, refuses, stays away and goes silent. Update `docs/cloud-deployment.md`, verifying `bun run check` passes

## Workflow follow-up

- Sync delta specifications to `openspec/specs/` and archive `fix-lost-cloud-machines-and-aws-login` once all task commits are reviewed and verified.
