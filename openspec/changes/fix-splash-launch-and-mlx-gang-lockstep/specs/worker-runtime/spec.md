# Worker Runtime Specification Delta

## MODIFIED Requirements

### Requirement: Opt-In Splash Engine Backend and Optional Soft Weight Release
The worker node agent SHALL support `engine: "splash"` (`SPLASH_BIN`), launching `splash serve` on `127.0.0.1` with the synced weights as `--model-dir`, an `OWNER/REPO`-shaped `--model` label derived from the model ID, the model ID as `--served-model-name` with `--announce-served-name`, `--max-context`, a `0700` persistent cache directory (`--persistent-cache` and `--cache-dir`), `--decode-gap 5000`, `--strict-thinking auto`, a synced `--draft-model` directory, and `extra_args`. It SHALL NOT change where Splash looks for the Hugging Face cache, and SHALL call `POST /v1/memory/release` on `StopEngine` when `SPLASH_SOFT_RELEASE=1`.

#### Scenario: Booting splash serve with persistent cache, draft weights, and supervised agent flags
- **WHEN** `neargpu-node-agent` starts an `engine: "splash"` bootstrap payload with `contextLength: 65536`, a synced draft model directory, and `extraArgs`
- **THEN** it SHALL ensure a `0700` persistent cache directory exists, spawn `splash serve` with `--model-dir <weights_path>`, `--persistent-cache`, `--cache-dir <cache_path>`, `--decode-gap 5000`, `--strict-thinking auto`, `--max-context 65536`, and `--draft-model <draft_path>`, and wait for `/health` `200 OK`

#### Scenario: Naming a model whose ID is not a repository name
- **WHEN** the model ID is `muse-glimmer-1.5-128k`, which has no `OWNER/` part
- **THEN** the worker SHALL pass a `--model` value that Splash accepts and SHALL pass `muse-glimmer-1.5-128k` as the served name, so that clients send and receive the catalog ID

#### Scenario: Refusing a draft model that is a single file
- **WHEN** the synced draft model of an `engine: "splash"` deployment is a file such as `draft.gguf`
- **THEN** the worker SHALL fail the start before spawning Splash, with an error that asks for a draft model directory

#### Scenario: Turning the persistent cache off
- **WHEN** `extraArgs` contains `--no-persistent-cache`
- **THEN** the worker SHALL pass neither `--persistent-cache` nor `--cache-dir`, and SHALL NOT pass `--no-persistent-cache` on to Splash

## ADDED Requirements

### Requirement: MLX Gang Ranks Survive Idle Gaps and Client Disconnects
The built-in `mlx_lm` sharded driver SHALL keep every rank running while no request arrives, and SHALL make all ranks stop generating on the same token, so that no request can leave the gang in a state that affects the next one.

#### Scenario: Answering after an idle gap
- **WHEN** a two-rank gang has answered a request and then receives none for longer than the follower's connect timeout
- **THEN** both ranks SHALL still be running and the next request SHALL be answered

#### Scenario: Answering after a client leaves mid-reply
- **WHEN** a client closes its connection while a streamed or a non-streamed reply is being generated
- **THEN** all ranks SHALL stop that reply on the same token without generating the rest of it, and the next request SHALL receive an intact reply

#### Scenario: Skipping a request whose client left while it was queued
- **WHEN** a client closes its connection while its request waits for an earlier reply to finish
- **THEN** Rank `0` SHALL drop the request without starting it on any rank
