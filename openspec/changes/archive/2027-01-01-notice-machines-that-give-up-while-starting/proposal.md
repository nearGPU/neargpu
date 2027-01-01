# Proposal

## Why

A rented machine can end before its worker has joined the Gateway: the storage refuses the key, the model doesn't fit into the GPU's memory, the worker can't reach the Gateway, or the provider can't deliver the machine after all. The Gateway doesn't notice, because it never asks the provider about a machine that is starting. It waits until `WORKER_JOIN_TIMEOUT_SEC` is over, which is 3 minutes by default and 15 minutes in our guides. Until then, every request for the model hangs, no new machine can start for it, and `ngpu fleet` says `starting` about a machine that is gone.

Nobody learns the reason either. The worker writes it only to the machine's log, and the log goes with the machine.

The tests of the guide to the first rented GPU showed both. On RunPod and EC2 this costs only time. But it meets people at their very first start, when a key or an address is most likely to be wrong.

## What Changes

- **The Gateway notices when a machine has ended.** While a machine starts, the Gateway asks the provider about it every 10 seconds. Once the machine has ended, the waiting requests get an error within 30 seconds, and the next request can start a new machine.
- **The worker tells the Gateway why its start has failed,** before it ends. If `llama-server` is the cause, the worker passes on the lines in which it says what went wrong.
- **A refusal by the storage takes one line:** the file's address, and the status, the error code and the message of the storage's answer. Today, the worker writes down the whole answer, and Amazon S3 repeats the ID of the key in it. From a standby Mac, this text goes to clients, so they get less to see there than before.
- **`ngpu fleet` shows the reason:** next to the machine while the provider still restarts the worker, and as a failed attempt afterwards. If the worker has reported nothing, the line names the address at which it should have reached the Gateway, because a wrong address is then the likely cause.
- **Clients learn which provider and which instance type it was, and that the machine has ended.** They don't get the reason, because it can name files, buckets or the account.
- **BREAKING for programs that use the Rust crates:** `ComputeProvider::status` also returns what the provider says about the machine. That the provider doesn't know a machine becomes a state there, and is no longer an error.

After a start with a model file that was cut off, the operator sees this (here with line breaks, and with only the first of three lines of `llama-server`):

```text
  [failed]  model=qwen3-4b provider=runpod instanceType="NVIDIA RTX A5000" 12s ago:
            the machine has ended before its worker had joined. The worker has reported:
            inference engine exited prematurely with exit status: 1: 0.00.392.414 E
            llama_model_load: error loading model: tensor 'token_embd.weight' data is not
            within the file bounds, model is corrupted or incomplete. The provider says: 3
            restarts, last exit code 1
```

And after a start with a wrong address:

```text
  [failed]  model=qwen3-4b provider=runpod instanceType="NVIDIA RTX A5000" 9s ago:
            the machine has ended before its worker had joined. The worker has reported
            nothing to https://old-address.example.com
```

A wrong address still shows late: once `WORKER_JOIN_TIMEOUT_SEC` is over, or once the worker has ended by itself. The worker first loads its model, and then tries to connect for as long as the deployment's `--idle-timeout`, which is 10 minutes by default.

**Non-goals**:

- Renting another machine by itself after one has failed. Most of these causes, such as a broken model file, would end the next machine too, and every machine costs money.
- Ending the provider's restarts early. RunPod restarts a failed worker up to three times as before, also if that can't help.
- A pause between failed starts. `design.md` says under "Risks" what that means for the costs.
- Machines whose worker has joined. There, the worker's connection tells how it is doing.
- Checking before an order, or before the download, whether a machine can reach the Gateway. That would make a wrong address show early, and deserves a change of its own.
- Showing how far a start has got, such as the progress of a download.
- Another default for `WORKER_JOIN_TIMEOUT_SEC`. It still ends the start of a machine that runs, but whose worker never joins.
- Standby Macs. They report a failed start already, and their operator has the worker's log at hand.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `provider-orchestration`: Say for every provider whether a machine is there, has ended or is not known, and what the provider says about it.
- `inference-gateway`: Notice machines that end during their start, take the worker's reason for it, and explain both to the operator and to the client.
- `worker-runtime`: Report a failed start on a rented machine, with the lines in which `llama-server` says what went wrong. Explain a refusal by the storage in one line.
- `operator-cli`: Show next to a machine that is starting what has gone wrong so far.

## Impact

- **Drivers**: all five in `crates/provisioner`, and the trait `ComputeProvider`.
- **Gateway**: `machines.rs` and `attempts.rs` in `crates/gateway/src/coordinator`, the route `GET /internal/fleet`, and a new route `POST /internal/nodes/start-failed`.
- **Worker**: `main.rs`, `engine.rs` and `s3_sync.rs` in `crates/node-agent/src`.
- **Protocol**: one more message in `crates/protocol`.
- **CLI**: `packages/cli/src/cli.ts`.
- **Docs**: `docs/api-reference.md` and `docs/cloud-deployment.md`. `docs/first-rented-gpu.md` follows with the release, because it describes the released version.
- No new setting, dependency or stored data. The keys need no further permission either: our guides already ask for the right to read Pods at RunPod, and for `ec2:DescribeInstances` at AWS.
