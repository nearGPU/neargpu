# Tasks

## 1. Drivers

- [x] 1.1 Let `status` of all five drivers say whether a machine is there, has ended or is not known, and what the provider says about it. Test each driver against the local stand-in with every state from the table in `design.md`, an unknown state, `404`, `500`, silence, an answer that isn't JSON and one that doesn't end. Test RunPod's `EXITED` before, between and after the restarts, and an answer that holds an order with its secrets. Verify `bun run check` passes

## 2. Gateway

- [x] 2.1 Ask the provider about machines that are starting, and give up those that have ended. Name a machine that was given up, also after `WORKER_JOIN_TIMEOUT_SEC`, in the failed attempts and in the reply, next to the instance types that were refused before it. Test a pod that is deleted, one that is gone within seconds, one between two restarts, a server with the status `ERROR`, an emulated instance that was terminated, a machine that isn't known yet, one that never is, a provider that is out of order or silent, a worker that joins right after the second answer, a replica that fails next to a running one, and the start after a failure. Update `docs/api-reference.md` and `docs/cloud-deployment.md`, verifying `bun run check` passes

## 3. Reports

- [ ] 3.1 Explain a refusal by the storage in one line, for downloads and uploads. Test a missing permission, an unknown key whose ID the storage repeats, a wrong secret, a file and a bucket that don't exist, a web page of 20,000 characters, and an address where nobody answers. Test that a client of a standby node gets to see neither the key's ID nor the page. Verify `bun run check` passes
- [ ] 3.2 Send the reason of a failed start from rented workers to `POST /internal/nodes/start-failed`, and show it as `startError` of the machine and in the failed attempts. Test a download that fails, an engine that fails, a second attempt that works, a wrong cluster token, an unknown and a used join token, a reason of 20,000 characters, a request of 17 KiB, a reason with control characters, and a secret that crosses the place where the worker or the Gateway shortens the text. Test the worker against a Gateway that answers `404`, one that can't be reached and one that stays silent, each time with the same exit status. Update `docs/api-reference.md`, verifying `bun run check` passes
- [ ] 3.3 Quote in this report the lines in which `llama-server` names the cause. Test the five cases from `design.md` with the recorded output of `llama-server`, an engine that writes without line breaks, and one that is killed. Test that every line still arrives in the worker's own log, and that a standby node and an engine that crashes later report only the exit status. Verify `bun run check` passes

## 4. CLI and guide

- [ ] 4.1 Show `startError` in `ngpu fleet`, and explain in `docs/cloud-deployment.md` what each new reason means and what to do about it. Test a machine with a report, one with control characters in it, and the answer of an older Gateway. Update `docs/api-reference.md`, verifying `bun run check` passes

## Workflow follow-up

- Tell operators in the notes of the next release that a start that fails now ends within half a minute after its machine and says why, and users of the crates what `status` returns.
- Change `docs/first-rented-gpu.md` together with that release, because it describes the released version: the sentence about a start that hangs, and the rows about `state=starting` in the last table.
- Before the release, and only after the maintainer has agreed to the price, let a pod at RunPod fail on purpose, with a model file that was cut off. Look at the states it goes through, at how long the Gateway takes to notice its end, and at what `ngpu fleet` says.
- Sync delta specifications to `openspec/specs/` and archive `notice-machines-that-give-up-while-starting` once all task commits are reviewed and verified.
