# Design

## Context

See `proposal.md` for the reasons. These facts shape the approach. They were seen with the real programs on one Mac, unless it says otherwise.

- **Compiled programs.** `bun build --compile` puts Bun's runtime into `ngpu`. That runtime reads `bunfig.toml` and `.env` from the current folder, unless two flags switch it off at the build. The npm packages run on Node, which reads neither.
- **Two starting points.** `bun run ngpu` runs `packages/cli/src/cli.ts`. All published programs start from `packages/cli/src/bin.ts`. In those, the bundler removes what `cli.ts` does only when it is started itself.
- **Python** puts the folder of a script first into its search path. Version 3.11 and later can leave it out with `-P`. macOS's developer tools bring version 3.9, which doesn't know that flag.
- **The emulator.** The docs promise its certificate and its keys for `127.0.0.1` and `localhost`. The code trusts the certificate everywhere, and uses the keys if the address contains one of the two names anywhere, as in `https://localhost.example.com`.
- **The built-in database** is PGlite, a PostgreSQL that runs inside the Control Plane. It has no lock in any version, and its documentation says never to open a folder from two processes. It creates a database only in an empty folder: even a hidden file there makes it fail.
- **The Control Plane** opens its database first and its port last, so a taken port comes too late to help. It never closes the database. Every start therefore begins with PostgreSQL's recovery, which opens and closes each file in the folder once.
- **SQLite's locks** are the ones that Bun offers on all systems. Another process gets its answer after two milliseconds, and the lock ends with the process, also after `kill -9`. On macOS, Bun uses the system's SQLite. On Linux it brings its own, which locks in the ordinary way: a process loses its lock as soon as any of its code closes the file. With such a SQLite, PGlite's recovery dropped the lock one to two seconds before the database was ready. macOS's own SQLite keeps it.

## Goals / Non-Goals

**Goals:**

- An installed program does the same in every folder.
- The tests try `ngpu` as it is released, and the release itself is tried once more.
- No second Control Plane opens a database that is in use.
- Nobody has to clean up after a crash before the next start.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Only a checkout names a checkout

`runNgpuCli` gets the folder of the checkout as an input. Only the part of `cli.ts` that runs when the file is started itself passes it, and takes it from its own place on the disk. Without it, `ngpu` doesn't look into any `target/` folder.

So `bun run ngpu` goes on as before, and the published programs don't even contain the folder. It also works from any other folder, because it no longer depends on the current one.

If the program can't be started because it doesn't exist, the error names `brew install neargpu/tap/ngpu`, `cargo install neargpu-node-agent` and `NODE_AGENT_BIN`.

_Alternatives:_

- Check whether the current folder is a checkout of nearGPU. Anybody can copy one.
- Drop the search in `target/`. Then every guide for a checkout would have to set `NODE_AGENT_BIN`.

### 2. One script compiles `ngpu`

`packages/cli/package.json` gets a script `compile` with both flags, `--no-compile-autoload-bunfig` and `--no-compile-autoload-dotenv`. The release workflow and the test use it, each with its own place for the result. So the flags can't get lost in one of them.

The test starts the compiled program and npm's bundle in a folder with a planted `bunfig.toml`, `.env` and both `target/` programs. It also starts the planted worker on purpose, through `NODE_AGENT_BIN` in the real environment. That shows that it would run if something named it. The release workflow does the first part again with the program from the finished archive.

### 3. The starter removes its own folder from Python's search path

The first lines of `mlx_lm_launcher.py` do it, before it imports anything that lies in a file. They leave the path alone if Python hasn't added the folder.

_Alternatives:_

- `python3 -I`. It also hides packages that the user has installed for themselves, and `mlx-lm` can be one of them.
- `python3 -P`, which doesn't exist before version 3.11.
- A new temporary folder for each start. Somebody would have to remove it, also after a crash.

### 4. The address decides about the emulator's files

An address is on the same machine if its host is `localhost` or a loopback address. The code takes the host out of the address and no longer searches the text. It does so with the parser of the AWS library, because another one can find a different host: for `https://0177.0.0.1`, the common parser for web addresses says `127.0.0.1`, and the library connects to `177.0.0.1`. If a program has no address of its own, `AWS_ENDPOINT_URL` counts, because the AWS library uses it then.

The certificate and the keys both follow this rule. `AWS_CA_BUNDLE` works as before, for every address.

### 5. Two locked files for each database folder

The Control Plane locks two empty files with SQLite, and keeps the locks until it ends: one beside the folder, such as `.data/pglite.lock`, and one in it, `control-plane.lock`. If another process has one of them, it ends after one second.

That second isn't there to wait for the other one, because a Control Plane that is running won't go away by itself. SQLite takes an exclusive lock in several steps. Two processes that ask at the same moment can be in each other's way, and then it refuses both: 10 of 240 pairs in a test. If they may ask again, one of them gets the lock: 240 of 240.

Each file covers what the other one can't:

| A second Control Plane starts                                       | File beside the folder | File in the folder |
| :------------------------------------------------------------------ | :--------------------- | :----------------- |
| while the first one is running                                      | refused                | refused            |
| on Linux, in the one to two seconds in which the first one starts   | refused                | gets in            |
| at the same moment, and the folder is still new                     | refused                | gets in            |
| in another container that shares only the folder                    | gets in                | refused            |
| while nobody can write beside the folder                            | gets in                | refused            |

The file in the folder is locked twice. The first time is before the database is opened, if there is one already. The second time is right afterwards, because a new folder has to be empty until then, and because the recovery drops the first lock on Linux.

If a file can't be locked for another reason, the other one is enough. If neither can, the Control Plane says so and starts.

The folder is locked and opened under its real name, so that two names for it lead to the same files. This has a side effect: a folder that is a link works now. PGlite itself can't open one.

This lives in a file of its own, which only the standalone server uses. Vercel and Cloudflare don't have `bun:sqlite`, and no database folder either.

_Alternatives:_

- One file. The table shows what each one misses. With only the file in the folder and an ordinary SQLite, a second start got into the database 0.8 and 1.4 seconds after the first one.
- `flock` on the folder, through Bun's interface for C libraries. It would need no file. But Bun's documentation calls that interface experimental, and advises against it in production.
- `O_EXLOCK` when opening the folder. Only macOS has it.
- A file with the process ID. After a crash, somebody has to judge whether that process is still the same one, and in a container every ID is small.
- Only ask for the port. Two Control Planes on one folder can have different ports.

### 6. A taken port ends the start before the database is opened

A Control Plane up to version 0.4.0 has no lock, and during an update it is likely to be still running. In two of two tries, the new one that was started beside it got the lock and destroyed the database. But both have the same port then. So between locking and opening, the new one takes its port for a moment and gives it back. If the port is taken, the start ends there, with the message that Bun has for it.

The lock still comes first. So for two Control Planes of the new version, the message goes on naming the folder.

_Alternative:_ Take the port at once and keep it, with status `503` until everything is ready. Whoever waits for the port would then find it open before the Control Plane can answer.

## Risks / Trade-offs

- [Two containers that share only the folder start within two seconds of each other, on Linux] → Not prevented in theory, and not seen in 24 tries with starts 0 to 5 seconds apart, half of them with a database that was in use before. Several Control Planes need a hosted PostgreSQL, and the docs say so.
- [Versions up to 0.4.0 don't look for the lock] → Decision 6 covers the usual update. If the older one has another port, or is started second, nothing prevents the damage. So the release notes say to stop the older one first.
- [The release workflow runs the tests only on macOS] → They use an ordinary SQLite there too, which locks in the same way as Bun's on Linux. On 2 January 2027 they also passed on Linux itself, in a container of Ubuntu 24.04 on arm64.
- [On a network drive without locks, SQLite can report a lock that nobody has] → The error names `DATABASE_URL`, which can point to another folder.
- [Somebody uses an installed `ngpu` with a worker that they have built in a checkout] → It now takes the worker from `PATH`, which can be an older one. The release notes name `NODE_AGENT_BIN`.

## Migration Plan

Nothing has to be migrated, and the order of the updates doesn't matter. Only the old Control Plane has to be stopped before the new one is started on the same folder. The two files for the lock appear at the next start. Going back to 0.4.0 works: it ignores them.

Who uses an installed `ngpu` with a worker from a checkout sets `NODE_AGENT_BIN`. Who keeps variables for the compiled `ngpu` in `.env` loads that file in the shell. Who uses an AWS emulator at another address sets `AWS_CA_BUNDLE`.
