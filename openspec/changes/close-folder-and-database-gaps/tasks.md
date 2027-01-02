# Tasks

## 1. What a program takes from the current folder

- [x] 1.1 Take the worker program only from `--node-agent-bin`, `NODE_AGENT_BIN` and `PATH`, and from `target/` only when `ngpu` runs from a checkout. Say how to get the program if there is none. Test npm's bundle in a folder with a planted program in `target/debug` and in `target/release`, the same programs when `NODE_AGENT_BIN` names one, `ngpu` from the source code in another folder, and every command that starts the worker without one in `PATH`. Update `docs/api-reference.md`, `docs/local-development.md` and the two package READMEs, verifying `bun run check` passes
- [x] 1.2 Compile `ngpu` with one script that switches off `bunfig.toml` and `.env` of the current folder, and use it in the release workflow. Test the compiled program in the folder of 1.1 with a planted `bunfig.toml` and `.env` as well, at `ngpu --help` and at `ngpu node join`, and let the workflow start the program from the finished archive in such a folder. Verify `bun run check` passes
- [x] 1.3 Remove the folder of the `mlx-lm` starter from Python's search path. Test the real starter with a planted module beside it, also with a Python that was told to leave the folder out itself. Say in `docs/local-development.md` to start a worker only in a folder of your own, verifying `bun run check` passes
- [x] 1.4 Use the emulator's certificate and keys only for an address on the same machine. Test a server with a certificate from that file at `127.0.0.1`, `localhost` and `[::1]` and under another name, an address that only contains `localhost`, a client without an address, `AWS_ENDPOINT_URL`, and `AWS_CA_BUNDLE`. Update `docs/api-reference.md` and `docs/local-development.md`, verifying `bun run check` passes

## 2. The database folder

- [x] 2.1 Keep a second Control Plane away from a database folder that is in use. Test with the real server: a second start on the same and on another port, several first starts at about the same moment, the same after the first one was killed, the folder under other names, a folder whose surroundings nobody can write to, files that can't be locked, and a database in memory. Repeat the second start with an ordinary SQLite, as on Linux, if the machine has one. Check the accounts after a restart each time. Update `docs/api-reference.md`, `docs/local-development.md` and `AGENTS.md`, verifying `bun run check` passes
- [x] 2.2 End a start whose port is taken before it opens the database, because a Control Plane of version 0.4.0 has no lock, and one that is still running during an update has the port. Test with the real server that it doesn't create the folder then. By hand, start the new one beside a running 0.4.0 and look at the accounts after the update, verifying `bun run check` passes

## Workflow follow-up

- Publish this change only together with its fixes, and release soon afterwards, because every version up to 0.4.0 has the faults that it describes.
- Begin the notes of that release with the two faults, and name what stops working: a worker from a checkout that an installed `ngpu` finds by itself, variables that the compiled `ngpu` takes from `.env`, and the emulator's certificate at another address.
- Decide with the maintainer whether to publish a security advisory for the versions up to 0.4.0.
- Sync delta specifications to `openspec/specs/` and archive `close-folder-and-database-gaps` once all task commits are reviewed and verified.
