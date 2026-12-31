# Design

## Context

See `proposal.md` for the reasons. These facts shape the approach:

- RunPod's create call takes one GPU type and never falls back to another one. Its API description tells clients to send one call per type, in their order of preference, until one is accepted. It also says that its list of free GPUs is no reservation.
- RunPod has no code for "sold out". It answers `400`, as it does for a request that breaks a rule, and explains the difference only in the text `detail`.
- EC2 answers `InsufficientInstanceCapacity` when a type is sold out. The status belongs to the 500 series, like that of a server error.
- After a timeout or a server error, nobody knows whether there is a machine. The Gateway turns away the worker of a machine whose order has failed, and RunPod and EC2 then delete the machine by themselves.
- An order contains `WORKER_BOOTSTRAP_JSON`, with the storage keys, the join token and the cluster token.
- Today the Gateway sends one order to each provider in turn, until one accepts. Its log has the status of a refusal, and only for EC2 the reason as well.

## Goals / Non-Goals

**Goals:**

- A sold-out GPU costs a request a moment, not its answer. RunPod's refusal in the first test took half a second.
- A start never leads to more machines than today.
- `ngpu fleet` tells the operator whether a GPU is sold out, the credit is used up or a name is wrong.
- No secret gets into a log, a reply or a terminal because a provider repeats it.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. One ordered list for all providers of a deployment

`instanceType` stays, and `fallbackInstanceTypes` comes next to it, as `fallbackProviderIds` does next to `providerId`. The Gateway goes through the whole list at one provider before it turns to the next. A name that appears twice is ordered once.

So nothing changes for existing deployments. An older CLI doesn't send the list, an older Gateway doesn't read it, and both go on with one type.

Nobody has to say which name belongs to which cloud, because each provider refuses names that it doesn't know. That costs one short call for each foreign name, and a line in `ngpu fleet`.

_Alternatives:_

- Types for each provider, such as `runpod-prod=NVIDIA RTX A5000`. No provider would get foreign names. But this needs a syntax of its own, since names contain spaces and a provider can have any ID, and it helps only deployments with more than one cloud. It can still be added later.
- A list in place of `instanceType`. Then the database, the Gateway and every client would have to change at the same moment.

### 2. The Gateway goes through the list, not the drivers

The Gateway already goes through the providers, so the instance types become an inner loop in the same place. A driver still orders one machine of one type.

Each order gets a worker ID and a join token of its own. The ID is the key by which RunPod and EC2 recognize a repeated call, and both refuse a used key for a different order.

Before each order, the Gateway checks whether the machine is still needed. Today it does this once for each provider. With a longer list there is more time for another start to finish first.

_Alternative:_ give the whole list to the driver. Then each driver would need the same loop, and would have to hand back what happened to each type.

### 3. What counts as a refusal

| Answer to an order                                                   | Is there a machine? | What the Gateway orders next                  |
| :------------------------------------------------------------------- | :------------------ | :-------------------------------------------- |
| `401`, `402` or `429`                                                | No                  | The first type at the next provider           |
| Any other `4xx`, and `InsufficientInstanceCapacity` on EC2           | No                  | The next type, or else as in the first row    |
| Timeout, broken connection, any other `5xx`, or an unreadable answer | Perhaps             | The first type at the next provider, as today |

The rule goes by the status and not by the text, because the texts aren't documented and can change. So a mistyped name also leads to the next type. The operator finds it in `ngpu fleet`.

The first row is about the login, the credit and the number of calls. They are the same for every type, so more orders would only repeat the answer.

After an unclear answer there may be a machine already. The Gateway then leaves this provider, as it does today. A provider in trouble will hardly do better with the next type, and each further order there could add another machine.

_Alternatives:_

- Ask RunPod for its list of free GPUs first, and order only those. That is one more call and one more permission for the key, and the first test has shown that the list can be wrong.
- Let RunPod queue the order. The wait has no known end, and RunPod doesn't accept the key against double orders together with the queue.

### 4. The provider's words go to the operator, without secrets

A provider's message can name the account, its limits or its credit. So it goes only to the Gateway's log and to `GET /internal/fleet`, which asks for the cluster token. Clients get the status and a pointer to `ngpu fleet` for the operator. On EC2 they get the error code in place of the status, because a sold-out type has the status of a server error.

The message can also repeat what was wrong with the order. OpenStack, for example, puts a value that it rejects into its message. So a driver prepares each message in this order:

1. It reads at most 64 KiB of the answer, and takes the text from the fields in which the providers explain a refusal. If there are none, it reports the status alone. On EC2, the AWS library reads the answer and hands over the code and the message.
2. It looks for the secrets of the order and of its own login. If the message contains one, or 12 characters in a row of one, it is left out as a whole. This also finds a secret that the provider has cut off. It looks a second time at the letters and digits alone, because the rest can come back escaped. OpenStack and EC2 get the order in Base64, so there the encoded order counts as a secret too.
3. It leaves out every run of more than 100 characters without a space, because that can be the order in another encoding.
4. It turns line breaks and other control characters into spaces, and cuts the message to 500 characters. The cut comes last, because a secret that is cut first can no longer be recognized.

_Alternative:_ replace only the secret and show the rest. A secret can come back escaped or in pieces, and each form that we forget would be a leak. A message that repeats the order doesn't say much else anyway.

### 5. The fleet keeps the failed attempts of the last start

Each start notes its failed attempts, and leaves the list with the model when it ends. It does so also when a later type has worked. Otherwise nobody would notice a mistyped first name, and every start would take the second GPU, which may cost more.

Standby Macs that were not available are in the list too. The list is kept in memory, and the next start of the model replaces it.

_Alternative:_ store failed starts in the database. That would give a history, but also rows that somebody has to limit and delete.

### 6. The instance type of a rented machine

`ngpu fleet` shows the type with which a machine was ordered. After a restart of the Gateway it is missing for the machines that run on, because their leases don't contain it. The provider's own page shows it for the machine's ID.

_Alternative:_ add it to the lease. That is another column and another field in the internal API, for a case that ends with the machine's idle timeout.

### 7. An error type for `spawn`

The error that `spawn` returns gets a type of its own, with the three cases from decision 3. So the compiler asks every driver for the case, and a new driver can't forget it. Programs that implement or call `ComputeProvider` have to be adapted, so this goes into a version with a new middle number.

_Alternative:_ keep `anyhow::Error` and let the Gateway look for the case inside. Nothing would break, but a driver that forgets it would silently never get to the second type.

## Risks / Trade-offs

- **A start can take a more expensive GPU than before.** → Only one that the operator has listed. The guide says to put the preferred one first, and `ngpu fleet` shows which one runs.
- **A GPU in the list can be too small for the model.** The start then fails on the machine, or the answers are slow. → The guide says to check the memory of every type, and where the providers list it.
- **The replicas of a deployment can run on different GPUs,** while `--max-concurrent` is the same for all of them. → The guide says to choose it for the slowest GPU in the list.
- **A long list delays the next provider.** RunPod's refusal took half a second. EC2's takes longer, because the AWS library repeats the call up to twice before, with pauses of up to three seconds in all. → The list has at most 32 further types, as many as a deployment can have fallback providers.
- **Two OpenStack clouds can use one name for different machines.** → Such a pair needs types for each provider, see decision 1. Until then, each cloud needs a deployment of its own.
- **Two things were known only from the providers' descriptions:** what their messages look like, since RunPod's was lost in the first test, and how they answer a name that they don't know. → The rule in decision 3 doesn't depend on the text. Two orders with made-up names at the real RunPod showed both on 2026-12-31: it answers with status `422` and the message `Unknown GPU type: NVIDIA RTX A0001`, each time in less than half a second, and rents nothing. A GPU that was sold out got status `400` on the same day.

## Migration Plan

1. Update the Control Plane first. The database gets a new column, so a hosted one needs `AUTO_BOOTSTRAP_SCHEMA=1` for the first request, as after every update. An older Control Plane would ignore the list of a newer CLI without a word.
2. Update the Gateway and the CLI. In between, everything works as before with the first type.
3. To use several types, delete the deployment and create it again with `--fallback-instance-types`.

To go back, install the earlier version. It ignores the column.
