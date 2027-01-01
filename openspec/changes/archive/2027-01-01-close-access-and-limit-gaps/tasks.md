# Tasks

## 1. Names, redirects and time limits

- [x] 1.1 Take names literally: encode them in the path of the lookup, compare the model and the provider in the answer, read `x-ngpu-provider` as UTF-8, and remove the entry of a name that couldn't be looked up. Test names with `?`, `#`, `/`, `..`, `%` and a line break, and U+FEFF after the provider's name, with `maxReplicas: 1` and a count of the ordered machines, both with a key for all models and with one for a single model. Test a model with a slash from the request to the reply, an answer about another model and about another provider, the header with `büro-mac` and with bytes that aren't UTF-8, and that 1,000 unknown names leave no entry behind. Update `docs/api-reference.md`, verifying `bun run check` passes
- [x] 1.2 Add the client builder that follows redirects only within the same server to `crates/provisioner`, and use it in the drivers for RunPod, Akash, OpenStack and Prime Intellect. Test each of the statuses `301`, `302`, `303`, `307` and `308` with a second server: it gets no request, the error names it without its path, an order counts as one without a clear answer, and a deletion isn't confirmed. Test a redirect within the same server, one from `https://` to `http://`, and one that never ends. Update `docs/cloud-deployment.md`, verifying `bun run check` passes
- [x] 1.3 Use that builder for all calls of the Gateway, the node agent and the local reconciler, end every call of the Gateway to the Control Plane after 30 seconds, and write the reason of a failed one to the log. Test the check of a key, a lookup, a request to an engine, a registration and an overflow shard with a server that redirects elsewhere, and the check of a key with a Control Plane that stays silent. Update `docs/api-reference.md`, verifying `bun run check` passes

## 2. A login for the catalog

- [x] 2.1 Let the Gateway read the models and the deployments with the internal secret, and answer `GET /v1/models` with status `502` if one of the two can't be read. Test a Control Plane that asks for the secret, an older one that ignores it, one that refuses it, and one that answers with something other than a list. Update `docs/api-reference.md`, verifying `bun run check` passes
- [x] 2.2 Send every call of `ngpu` through one function that adds the login, follows no redirect and explains a refused login. Send a stored login or cluster token only to the address beside it. Test every list with a login, without one and with one that has ended, both stored secrets with another address, secrets from a flag and from a variable, `ngpu login` with another Gateway, and a redirect during `ngpu login` and `ngpu providers add`, under Bun and Node. Update `docs/api-reference.md`, where four environment variables of `ngpu` are missing, and `packages/cli/README.md`, verifying `bun run check` passes
- [x] 2.3 Let the benchmark runner read the model's settings and the usage with a login, check both before the first task, and accept `--token`. Test a run with an account of its own, with `--api-key` and each of the three places for a login, with a stored login for another address, without a login, and with one that has ended. Update `docs/benchmarks.md` and `docs/cloud-deployment.md`, verifying `bun run check` passes
- [x] 2.4 Check the login for everything under `/api/v1` in one place, and accept the internal secret for the two lists of the Gateway. Test all registered routes and an unknown one without a login, with an API key and with the internal secret. Update `docs/api-reference.md` and `AGENTS.md`, and let `scripts/e2e-offline.ts` read the usage with a login, but run it only when the maintainer asks for it. Verify `bun run check` passes

## 3. Input and output of `ngpu`

- [x] 3.1 Give each command a table of its flags, and refuse everything else before anything is sent or started. Test a mistyped flag, a flag of another command, a missing and an empty value, a list of commas, a value for a switch, `10m`, `1.9` and `-5` where a whole number belongs, a word too many, a password and an `--extra-arg` with a dash at the beginning, and `--help`. Check every `ngpu` command in the guides against the tables. Update `docs/api-reference.md`, verifying `bun run check` passes
- [x] 3.2 Replace control characters in every value that `ngpu` prints, and in its errors. Test every list with a name that contains U+001B, U+009B, U+202E, a tab and a line break, an error of the Control Plane and of the Gateway, the device login, and that `--json` stays as it is. Update `docs/api-reference.md`, verifying `bun run check` passes

## 4. Input of the Control Plane

- [x] 4.1 Refuse every body under `/api/v1` that isn't JSON, and every field that a route doesn't know, also inside another object. Keep ignoring unknown fields under `/internal`. Test both with every registered route and that nothing in the catalog changes, a misspelled field in each object and the same body without it, a key from `{}`, and a Gateway that sends more fields. Update `docs/api-reference.md`, verifying `bun run check` passes

## Workflow follow-up

- Publish this change only together with its fixes, because 0.1.0 and 0.2.0 have the gaps that it describes, and release soon afterwards.
- Begin the notes of that release with the order of the updates, which differs from the one in `fall-back-to-other-instance-types`, and with what stops working: addresses that redirect elsewhere, reading the catalog without a login, a stored login at another address, and input that `ngpu` and the Control Plane used to ignore.
- Try the order of the updates with the programs of 0.1.0 and with those of 0.2.0 as the starting point. Done on 2027-01-01 with debug builds: the migration plan in `design.md` has the result.
- Decide with the maintainer whether to publish a security advisory for 0.1.0 and 0.2.0.
- Sync delta specifications to `openspec/specs/` and archive `close-access-and-limit-gaps` once all task commits are reviewed and verified.
