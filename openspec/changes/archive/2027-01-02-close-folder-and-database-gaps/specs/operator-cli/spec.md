# Delta for operator-cli

## ADDED Requirements

### Requirement: Independence From the Current Folder
An installed `ngpu`, compiled or from npm, SHALL NOT run a file or read settings from one only because it lies in the folder in which `ngpu` is started. Files that the user names with a flag, an argument or a variable of the environment are not affected.

#### Scenario: Settings for Bun in the folder
- **WHEN** the compiled `ngpu` is started with any command in a folder whose `bunfig.toml` names a script to preload and whose `.env` sets `NODE_AGENT_BIN`
- **THEN** the script SHALL NOT run, and the value from `.env` SHALL have no effect

#### Scenario: A worker program in the folder
- **WHEN** an installed `ngpu node join` is started in a folder that contains `target/debug/neargpu-node-agent` and `target/release/neargpu-node-agent`
- **THEN** it SHALL start the program from `PATH`, and neither of the two in the folder

### Requirement: Finding the Worker Program
`ngpu` SHALL start the worker program that `--node-agent-bin` names, else the one that `NODE_AGENT_BIN` names, else `neargpu-node-agent` from `PATH`. When `ngpu` runs from its source code, a worker that was built in the same checkout SHALL come before the one from `PATH`. If the program does not exist, `ngpu` SHALL say how to install it or name it.

#### Scenario: Running from a checkout
- **WHEN** `bun run ngpu node join` runs in a checkout that contains `target/debug/neargpu-node-agent`, and nothing names another program
- **THEN** `ngpu` SHALL start that program

#### Scenario: No worker program
- **WHEN** an installed `ngpu node join` runs on a machine without `neargpu-node-agent` in `PATH`, and nothing names one
- **THEN** it SHALL fail with a message that names the ways to install the program, and `NODE_AGENT_BIN`
