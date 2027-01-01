# Proposal

## Why

The tests of the cloud drivers have also shown five gaps in access and in limits. Versions 0.1.0 and 0.2.0 have all of them.

- **An API key can do more than it should.** The Gateway counts machines under the name that a client sends, but the Control Plane can read the same name differently. With `--max-replicas 1`, one request each for `qwen?1`, `qwen?2` and `qwen#3` starts three rented machines. A key for a single model can do this too, with an invisible character after the provider's name. The Gateway also remembers every name that it doesn't know: in a test, 200 requests with very long names added more than 600 MB to its memory. And a model with a slash in its name can't be used at all.
- **Secrets can leave with a redirect.** When a server answers that something has moved, nearGPU's programs ask at the new address and take their secrets along. This concerns the logins for Akash and OpenStack, the cluster token and the internal secret. With some redirects the whole request goes along, such as an order with storage keys or a login with its password.
- **The catalog is open.** Everyone who can reach the Control Plane can read the providers, the models with their storage addresses, the deployments, the jobs, and when and how much each API key was used. Prompts, keys and passwords are not among it.
- **`ngpu` ignores what it doesn't understand.** `ngpu keys create --modles qwen` creates a key for all models, and `--idle-timeout 10m` sets ten seconds. Its lists also print names just as they are stored, with characters that a terminal obeys.
- **The Control Plane does so too.** A request for a key with `allowedModles` in place of `allowedModels` creates a key for all models, and so does one with a comma too many.

Closing them breaks compatibility in a few places. The next version, 0.3.0, does so anyway.

## What Changes

- **Names are taken literally.** The Gateway asks for exactly the model and the provider that the client has named, and starts nothing if the answer is about another one. So the limit on machines holds, and a model such as `Qwen/Qwen3-4B` can be used. The Gateway forgets names that it couldn't look up. It also stops ignoring a provider in the header `x-ngpu-provider` whose name has letters such as `ü`. Until now, such a request went to the default provider.
- **Secrets stay with the server they are meant for.** The drivers, the Gateway and the worker follow a redirect only within the same server, and `ngpu` follows none. **BREAKING** for an address with `http://` that only leads to `https://`: the error names the server to use instead.
- **Every call from the Gateway to the Control Plane ends after 30 seconds at the latest.** Some have no limit today, such as the check of an API key.
- **BREAKING: Reading the catalog needs a login.** This holds for the lists of providers, models, adapters, deployments and jobs, and for the usage. `ngpu` sends the stored login with them.
- **`GET /v1/models` on the Gateway keeps working with an API key.** The Gateway reads the catalog with the secret that it shares with the Control Plane. If that fails, the client gets an error, and no longer an empty list.
- **The benchmark runner uses a login too,** and checks it before the first task. With `--api-key`, it takes the login from `--token`, `NGPU_TOKEN` or `ngpu login`.
- **BREAKING: A stored login goes only to its own server.** Otherwise `ngpu models list --control-plane-url <another address>` would now hand it over. The same holds for the stored cluster token.
- **BREAKING: `ngpu` refuses what it doesn't understand,** before it sends or starts anything: unknown flags, missing or empty values, numbers with a unit, and words too many.
- **`ngpu` shows control characters as text,** in its lists and in errors.
- **BREAKING: The Control Plane refuses a body that it doesn't understand:** one with an unknown field, one that isn't JSON, and an empty one. Until now, it left out the field, or took the body for `{}`.

**Non-goals**:

- Different rights for different operators. Every account can still read and change everything.
- Reading the catalog with an API key. `GET /v1/models` already shows the owner of a key which models they can use.
- One limit for all ways to name a provider. The Gateway counts `qwen` and `qwen@runpod-prod` separately while they start, so both at the same moment can still start two machines.
- A limit in money. That is still the credit or the budget at the provider.
- Unknown parameters in an address, such as `/api/v1/usage?apiKeyID=…`. They only choose from what an operator may read anyway.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `inference-gateway`: Take names literally, keep the internal secret with the Control Plane, limit the time of every call to it, and report a catalog that can't be read.
- `provider-orchestration`: Keep the login and the order for a provider with that provider.
- `worker-runtime`: Keep the cluster token with the Gateway.
- `control-plane`: Require a login for everything under `/api/v1`, except for two lists that the Gateway reads with its own secret, and refuse a body that isn't understood.
- `operator-cli`: Send a login with every list, keep stored secrets with their servers, refuse what isn't understood, and show control characters as text.
- `agentic-benchmarking`: Read the model's settings and the usage with a login that is checked first.

## Impact

- **Gateway**: `crates/gateway/src/{coordinator,auth_cache,main,proxy}.rs`.
- **Drivers and worker**: `crates/provisioner`, `crates/node-agent` and `crates/local-reconciler`.
- **Control Plane**: `apps/control-plane/src/app.ts`.
- **CLI**: `packages/cli/src/{cli,config}.ts`.
- **Benchmark runner**: `packages/bench/src/{cli,runner,scorecard}.ts`, with a new flag `--token`.
- **Order of the updates**: the Gateway first, then `ngpu`, then the Control Plane. With an updated Control Plane, the lists of an older `ngpu` fail, and an older Gateway lists no models. Inference goes on.
- **Scripts** that read the catalog without a login get status `401`. `scripts/e2e-offline.ts` is one of them. Scripts that send a body with an unknown field, or none at all, get `400`.
- **Docs**: `docs/api-reference.md`, `docs/cloud-deployment.md`, `docs/benchmarks.md`, `packages/cli/README.md` and `AGENTS.md`.
- No new dependency, and no change to the database.
