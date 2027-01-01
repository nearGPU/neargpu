# Design

## Context

See `proposal.md` for the reasons. These facts shape the approach:

- After an order, the Gateway only waits: for the worker, or until `WORKER_JOIN_TIMEOUT_SEC` is over. Every driver can ask for a machine's state, but nothing calls that.
- A rented worker loads its model first and connects to the Gateway only then. What goes wrong before that stands only in its log.
- On RunPod, a failed worker is restarted up to three times, and then the pod is deleted. A worker that ends with status `0` is not restarted. That happens when it had no connection to the Gateway for as long as the idle timeout, which is 10 minutes by default. On EC2, a worker has one attempt, and then the machine shuts itself down. On Akash, OpenStack and Prime Intellect, a machine runs on without its worker.
- A provider may not know a machine yet that it has just created. EC2 can take a few minutes. So the Gateway takes "not found" for the end of a deletion only if the machine is at least five minutes old.
- After a restart, the Gateway deletes the machines whose worker had not joined. So only machines that it has ordered itself are ever `starting`, and it knows the secrets of their orders.
- RunPod's API description has a state `EXITED`, and doesn't say whether a pod has it between two restarts. But each answer also holds the number of restarts and the last exit code.
- The same answer holds the whole order, with the storage keys, the join token and the cluster token.
- `llama-server` names the cause first and then what follows from it. After a model file that was cut off, its last line is only `exiting due to model loading error`.
- When the storage refuses a download, the worker's error holds the whole answer. Amazon S3 repeats the ID of an unknown key in it. If a web page answers in place of the storage, the error holds the whole page. In a test with the released worker, that made 21,735 characters.

## Goals / Non-Goals

**Goals:**

- The Gateway knows within 30 seconds that a machine has ended, at every provider that can be asked.
- One odd answer doesn't end the start of a healthy machine.
- `ngpu fleet` alone tells the operator what to change.
- As today, a start rents one machine at most, and none stays behind.
- Clients get no text that a rented worker, its engine or a provider has written.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. The Gateway asks the provider

While a machine is `starting`, the Gateway asks its provider every 10 seconds how it is. After failed calls, the pauses grow to at most a minute. It stops when the worker has joined.

The first question comes 2 seconds after the order. If the host has the image already and the worker fails at once, RunPod deletes the pod within seconds. A provider that was asked only after that would say "not known", and this counts only for a machine that it has known before (decision 2).

Each call has the usual limit of 30 seconds, and a slow one delays neither the worker nor the end of `WORKER_JOIN_TIMEOUT_SEC`. The drivers read at most 1 MiB of an answer, except on EC2, where the AWS library reads it.

A report from the worker can't replace this. A worker can't tell that its image was not found, that the system has killed it, or that it doesn't reach the Gateway.

_Alternatives:_

- Let the worker connect before it loads the model, as a standby Mac does. The Gateway would see at once when the worker goes, and a wrong address would show after seconds. But an older Gateway would take the first message for a worker that is ready, and a machine whose worker never runs would still go unnoticed. This can come later, next to the questions.
- A shorter `WORKER_JOIN_TIMEOUT_SEC`. It has to be long enough for the largest download, so it can't be short for a failure as well.

### 2. What counts as the end

| Answer                                                                                     | Counts as     |
| :----------------------------------------------------------------------------------------- | :------------ |
| EC2: `shutting-down`, `terminated`, `stopping`, `stopped`                                  | Ended         |
| RunPod: `TERMINATED`, `ERROR`, and `EXITED` if the restart policy doesn't start it again   | Ended         |
| OpenStack: `ERROR`, `DELETED`, `SHUTOFF`                                                   | Ended         |
| Akash: `closed`. Prime Intellect: `TERMINATED`, `STOPPED`                                  | Ended         |
| Status `404`, and `InvalidInstanceID.NotFound` on EC2                                      | Not known     |
| Every other state or status, an answer that can't be read, and no answer within 30 seconds | Says nothing  |

RunPod starts a pod again if its last exit code isn't `0` and the restarts are not used up. The driver takes both numbers from the answer.

The Gateway gives a machine up after two answers in a row that say "ended" or "not known". An answer that shows the machine starts the count again. "Not known" counts only if the provider has known the machine before, or if the machine is at least five minutes old. Before the Gateway acts, it looks again whether the worker has joined, under the lock under which workers join.

An answer that says nothing changes nothing. So if a provider is out of order, the Gateway waits as long as today.

Tried at AWS on 1 January 2027, with a worker whose model file doesn't exist: EC2 showed the instance as `shutting-down` about 15 seconds after the worker had failed, and the waiting request failed 12 seconds later. Two healthy workers, which needed two minutes to join, were left alone.

_Alternative:_ take the first answer. That is 10 seconds faster in a case that takes minutes today. But a provider can answer from data that lags behind, and that could then end a healthy start.

### 3. The worker reports, and the provider's restarts stay

Before a rented worker ends because its start has failed, it sends the reason to `POST /internal/nodes/start-failed`, with the cluster token and the join token of its machine. It waits at most 10 seconds for the answer, and then ends with the same status as before, because RunPod decides by that status whether to restart it.

The Gateway refuses a request of more than 16 KiB with `413`. The worker sends at most 2,000 characters, which always fit. Otherwise a long reason would be refused, and `ngpu fleet` would say that the worker has reported nothing.

The Gateway keeps the last report and goes on waiting. A download that broke off often works the second time. The report becomes the reason once the provider says that the machine has ended, or once the time is over.

This is a call of its own and no message through the tunnel. A tunnel has to be opened, registered and closed, for one sentence. An older Gateway answers the call with `404`, and the worker ends as before.

_Alternatives:_

- Give the machine up with the first report. Then one broken download would end the whole start, and the three restarts would be there for nothing.
- Read the worker's log from the provider. Each provider has its own way to do that, the log is long, and on RunPod it goes with the pod.

### 4. What the operator and the client see

The operator gets the whole reason, in `ngpu fleet` and in the Gateway's log: what has happened, what the worker has reported or that it has reported nothing and where, and what the provider has last said about the machine. The address is there because of the likeliest mistake: the Gateway's public address has changed or was mistyped. The worker can't report that, and its silence is the only sign of it.

The client gets only what has happened, with the provider and the instance type, next to the other attempts of the same start.

Both foreign texts go through the filter that exists for a provider's message about a refused order. It leaves out a text that repeats a secret, makes one line of the rest and cuts it to 500 characters, in this order. It runs in the Gateway before the text is logged, kept or shown. The worker may have shortened the text before that. The filter recognizes a secret by any 12 characters in a row, so at most 11 characters of one could get through.

### 5. What the worker says about the storage

If the storage refuses a file, the worker's error names the file, and the status, the error code and the message of the answer:

```text
S3 GetObject failed for s3://my-models/qwen3-4b/model.gguf.manifest.json: 403 Forbidden,
InvalidAccessKeyId: The AWS Access Key Id you provided does not exist in our records.
```

It names the file that was really asked for, here the manifest that `ngpu models push` uploads next to the parts of a model. Somebody who has uploaded a plain `model.gguf` would otherwise read that this file doesn't exist.

With the whole answer, as today, the filter would leave this text out, because it repeats the ID of the key. So the operator would learn nothing about one of the likeliest mistakes. Uploads get the same wording. So do standby Macs, whose errors go to clients.

Some storages repeat the key in the message itself. So the message goes through the filter of decision 4 in the worker as well, with the worker's own keys.

If the storage can't be reached, the error says why, such as `Connection refused`. If a web page with the status `200` comes instead of the manifest, the error says that this is not the manifest of a model. The parser's own error isn't passed on, because it can quote what it has read.

### 6. The lines of `llama-server`

The worker passes each line of `llama-server` on to its own log, as before, and keeps the last 200, because a crash can write a long backtrace after its cause. If `llama-server` ends during the start, the worker reports the first three lines about an error. It shortens each to 400 characters, as it does for other engines today.

`llama-server` marks the lines of its log with a level, and then only `E` counts. A warning doesn't, even if it says `failed`: when the memory is too small, such a warning comes before the cause. Some lines have no mark, such as those of a crash, or the system's line about a missing library. They count if they contain `error`, `fail` or `what():`, with which Linux introduces the message of an exception.

If no line is about an error, the worker reports the last one, but only if `llama-server` has ended by itself. If it was killed, its last line says nothing about that.

Tried with the output of llama.cpp 1.2.0 on a Mac, the first of these lines names the cause in all five cases: a file that was cut off, a file that is no model, too little memory, an unknown flag and a flag with a wrong value. The last line alone names it in one of them, the unknown flag. The mark is needed for the file that is no model. The line `E gguf_init_from_reader: invalid magic characters` contains neither word.

Only rented machines report these lines, and only when a start has failed. What a standby node reports, and what a worker says when its engine crashes later, also goes to clients. There, `llama-server`'s lines could show a path on the operator's Mac, or a part of somebody else's request. So a standby node doesn't read them at all. They go straight to its terminal, as before.

_Alternative:_ report all 200 lines. Then the operator has to look for the cause in a wall of text, and the filter would leave all of it out because of one secret in one line.

### 7. After the end, everything goes as after the time limit

The waiting requests get the error, and the failed attempt goes on the list of the model's last start. The Gateway turns the machine's worker away from then on, and asks the provider to delete the machine until that is confirmed. So even a wrong conclusion leaves no machine running. It costs one failed start.

A start leaves its list of failed attempts with the model before the Gateway begins to ask about the machine. Otherwise the list could arrive after the machine's own failure, and replace it.

A pod that is already gone stays in `ngpu fleet` as `deleting` until it is five minutes old. It costs nothing and holds up no request.

_Alternative:_ take such a pod off the list at once, because the provider has known it before. That would save one line for a few minutes, and weaken the rule that keeps nearGPU from forgetting a machine that runs.

### 8. What `status` returns

`ComputeProvider::status` returns the state together with what the provider says about it, and "not known" becomes a state. Programs that call or implement it have to be adapted, so this goes into a version with a new middle number.

_Alternative:_ a second function next to `status`. Nothing would break, but there would be two ways to ask the same question, and the old one would go on calling a deleted machine an error.

## Risks / Trade-offs

- **A client that repeats its request at once rents the next machine sooner than today.** → There is still only one start at a time for a model at a provider. So while clients keep asking, a model that can't start costs about as much as one that runs. A pause between failed starts can follow if this isn't enough.
- **RunPod doesn't document which state a pod has between two restarts.** → The rule goes by the restarts and the exit code, and asks for two answers. Before the release, a pod that fails on purpose can show the states, if the maintainer agrees to the price.
- **On Akash, OpenStack and Prime Intellect, a machine runs on after its worker has failed.** → There the Gateway waits for `WORKER_JOIN_TIMEOUT_SEC` and then deletes the machine, as today. But `ngpu fleet` shows the worker's report at once.
- **A later `llama-server` may word its errors differently.** → Then the worker reports the last line, if `llama-server` has ended by itself. Its log still has all lines.
- **Each machine that is starting causes six calls a minute, and seven in its first one.** RunPod counts all calls of an account together, and its documentation names a limit of 60 a minute as an example. Ten machines that start at once would use that up, and RunPod would then refuse orders and deletions too. → A refused call makes the pauses longer and doesn't end the start. A refused deletion is repeated, and a refused order fails as it does today.
- **A worker from another image can send a long or misleading report.** → It needs both tokens, each machine has one report, the Gateway takes at most 16 KiB, and `ngpu fleet` shows control characters as text.

## Migration Plan

1. Update the Gateway. It orders the worker image of its own version, so both parts arrive together.
2. Your own worker image reports nothing until it is built from this version. Until then, the operator sees only what the provider says.
3. A worker of this version next to an older Gateway ends as before, because its report is refused.

To go back, install the earlier version. Nothing is stored.
