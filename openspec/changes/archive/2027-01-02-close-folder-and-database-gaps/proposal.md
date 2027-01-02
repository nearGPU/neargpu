# Proposal

## Why

Every version up to 0.4.0 has two serious faults. Both were seen with the released programs.

- **An installed `ngpu` runs what the current folder contains.** In a repository that somebody else has written, that is their code, and it runs with the user's rights. Where `ngpu` is a compiled program, as with Homebrew, it runs the script that a `bunfig.toml` in the folder names. It does so at every command, even at `ngpu --help`. It also reads the folder's `.env`, which can name another worker program. And every installed `ngpu`, the one from npm too, starts `target/debug/neargpu-node-agent` of the folder in place of the installed worker. `ngpu node join` hands that program the cluster token, and `ngpu models push` the keys of the storage.
- **A second Control Plane destroys the database.** It opens the database that the first one is using, finds its port taken, and ends. The first one goes on as if nothing had happened. But after its next stop, the database can't be opened any more. Accounts, API keys, providers and models are lost. This happened in three of three tries. It concerns the built-in database, which lies in a folder, and not a hosted PostgreSQL.

A search for more places like the first one has found two smaller ones:

- The worker writes the Python script that starts `mlx-lm` into its cache, by default `.data/worker-cache` in the current folder. Python looks for modules beside the script first. So a file named `inspect.py` in that place runs instead of Python's own module.
- Every program that uses S3 or EC2 trusts the certificate of the local AWS emulator, `.data/aws-emulator/9297/ca.pem` in the current folder. It should do so only for the emulator, but does for every address. Whoever can place that file, and sits between the user and the storage, can read and change what is sent.

## What Changes

- **BREAKING: The compiled `ngpu` ignores `bunfig.toml` and `.env` in the current folder.** Variables that it has read from there until now have to be set in the shell.
- **BREAKING: An installed `ngpu` takes the worker program only from `--node-agent-bin`, `NODE_AGENT_BIN` or `PATH`.** With `bun run ngpu` in a checkout, the worker that was built there still comes before the one from `PATH`.
- **`ngpu` says how to get the worker program if there is none.** Today, it only reports `spawn neargpu-node-agent ENOENT`.
- **Python no longer looks for modules in the worker's cache.**
- **BREAKING: The emulator's certificate counts only for an address on the same machine.** An emulator elsewhere needs `AWS_CA_BUNDLE`.
- **A Control Plane keeps its database folder to itself.** A second one on the same folder ends before it opens the database, and names the folder. So does a start whose port is taken, because an older version that is still running has no lock.

**Non-goals**:

- Another place for the worker's cache. It stays in the current folder by default, and the worker takes a file there for the model if its size fits. So start a worker only in a folder of your own. The guides will say so.
- The local reconciler, which starts `./target/debug/neargpu-node-agent`. It is for development in a checkout, and isn't published.
- Two Control Planes on one built-in database. Several of them need a hosted PostgreSQL.
- Repairing a database that two Control Planes have already opened.

## Capabilities

### New Capabilities

_(None.)_

### Modified Capabilities

- `operator-cli`: Keep an installed `ngpu` independent of the current folder, and say where it finds the worker program.
- `worker-runtime`: Keep Python away from modules in the worker's cache.
- `provider-orchestration`: Trust the emulator's certificate only for an address on the same machine.
- `control-plane`: Let only one Control Plane use a database folder.

## Impact

- **CLI**: `packages/cli/src/cli.ts`, and a script `compile` in `packages/cli/package.json`, so that the tests try the program that is released.
- **Release**: `.github/workflows/release.yml` uses that script, and starts the packed program in a folder with planted files.
- **Worker and drivers**: `crates/node-agent/src/mlx_lm_launcher.py` and `crates/provisioner/src/aws_client.rs`.
- **Control Plane**: `apps/control-plane/src/server.ts`, with a new file `database-lock.ts` beside it. A built-in database in `.data/pglite` gets two empty files, `.data/pglite.lock` and `.data/pglite/control-plane.lock`.
- **Docs**: `docs/api-reference.md`, `docs/local-development.md`, `packages/cli/README.md` and `packages/neargpu/README.md`.
- No new dependency, no new flag or variable, and no change to the tables of the database.
