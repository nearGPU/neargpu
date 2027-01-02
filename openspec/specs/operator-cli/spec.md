# operator-cli Specification

## Purpose

Provides an operator command-line interface (`@neargpu/cli`, `ngpu`) for operator authentication, model weight sharding and catalog registration, provider and deployment configuration, scoped API key lifecycle, remote Metal node onboarding, and live fleet/usage inspection.

## Requirements

### Requirement: Operator Authentication and Configuration Persistence
The CLI SHALL support authenticating against a local or cloud Control Plane via Better Auth email sign-in/sign-up or OAuth 2.0 Device Authorization (`deviceAuthorization`), persisting the session token and endpoint URLs in a user-scoped configuration file with `0600` permissions.

#### Scenario: Logging in to the Control Plane and saving operator credentials
- **WHEN** an operator runs `ngpu login` with email credentials or device-code approval against a Control Plane URL
- **THEN** the CLI SHALL store the resulting Bearer session token and target URLs in `~/.config/neargpu/config.json` with `0600` permissions

### Requirement: One-Command Model Push and Topology Management
The CLI SHALL expose commands to seed local model files into S3/R2 and register catalog records (`ngpu models push`, `ngpu models list`), manage compute providers (`ngpu providers add`, `ngpu providers list`), create deployments with optional fallback providers (`ngpu deployments create`, `ngpu deployments list`), and issue, list, or revoke harness API keys (`ngpu keys create`, `ngpu keys list`, `ngpu keys revoke`).

#### Scenario: Pushing a GGUF model to S3 and registering a deployment
- **WHEN** an authenticated operator runs `ngpu models push` with a local `.gguf` file and `s3://` destination followed by `ngpu deployments create`
- **THEN** the CLI SHALL invoke `neargpu-node-agent seed-s3`, register the model via `POST /api/v1/models`, and bind the deployment via `POST /api/v1/deployments`

### Requirement: Remote Node Join and Fleet Observability Commands
The CLI SHALL provide `ngpu node join` to launch `neargpu-node-agent standby` connected to the Gateway's `/internal/tunnel` endpoint, along with `ngpu fleet` and `ngpu usage` to inspect active workers and token/latency telemetry.

#### Scenario: Joining a secondary Mac as a standby Metal node
- **WHEN** an operator runs `ngpu node join --gateway-url <ws_or_https_url> --cluster-token <secret>` on a separate machine
- **THEN** the CLI SHALL start `neargpu-node-agent standby` connected outbound to `/internal/tunnel` without opening inbound listening ports

### Requirement: Speculative Model Flags and LoRA Adapter CLI Lifecycle
The `ngpu` CLI SHALL accept speculative decoding options (`--spec-type`, `--spec-ngram-min`, `--spec-ngram-max`, `--spec-ngram-match`, `--spec-draft-s3-uri`, `--spec-draft-max`) on `ngpu models push`, manage LoRA adapters via `ngpu adapters push`, `ngpu adapters list`, and `ngpu adapters delete`, and accept `--adapters <id[:scale],...>` on `ngpu deployments create`.

#### Scenario: Uploading a LoRA adapter and binding it to a deployment
- **WHEN** an authenticated operator runs `ngpu adapters push` with a local `.gguf` adapter followed by `ngpu deployments create --adapters repo-lora:0.8`
- **THEN** the CLI SHALL invoke `neargpu-node-agent seed-s3`, register the adapter via `POST /api/v1/adapters`, and create the deployment with `loraAdapters: [{ id: "repo-lora", scale: 0.8 }]`

### Requirement: CLI Adaptation Jobs and Benchmark Promotion Commands
The `ngpu` CLI SHALL expose `ngpu adapt quantize`, `ngpu adapt finetune`, `ngpu adapt jobs`, and `ngpu adapt gate` commands to record adaptation jobs, invoke `neargpu-node-agent run-job`, and compare candidate vs baseline benchmark scorecards before promoting adapted models.

#### Scenario: Running an offline imatrix quantization and benchmark gate from the CLI
- **WHEN** an operator runs `ngpu adapt quantize` followed by `ngpu adapt gate --job-id <id> --baseline <scorecard.json> --candidate <scorecard.json>`
- **THEN** the CLI SHALL execute `neargpu-node-agent run-job`, evaluate non-regression on `% Resolved`, and update the job status to `promoted` or `rejected` via `PATCH /api/v1/jobs/:id`

### Requirement: CLI Provider-Pinned Key Issuance and Inspection
The `ngpu` CLI SHALL accept an optional `--provider <providerId>` flag on `ngpu keys create` to pin issued harness API keys to a target compute provider, and SHALL display any pinned provider binding in `ngpu keys list` output.

#### Scenario: Issuing and listing a provider-pinned harness API key from the CLI
- **WHEN** an authenticated operator runs `ngpu keys create --name opencode-mac --models qwen-coder --provider mac-studio` followed by `ngpu keys list`
- **THEN** the CLI SHALL pass `providerId: "mac-studio"` to `POST /api/v1/keys` and display the `mac-studio` provider binding in `ngpu keys list`

### Requirement: CLI Thunderbolt Gang Join Flags and Fleet Interconnect Inspection
The `ngpu` CLI SHALL accept optional `--peer-addr <ip>` and `--rdma-device <iface>` flags on `ngpu node join` (forwarding them to `neargpu-node-agent standby`), accept `--engine mlx` on `ngpu models push`, and display standby `peerAddr` and RDMA capability in `ngpu fleet` output.

#### Scenario: Joining a Thunderbolt-bridged Mac and inspecting fleet interconnect status
- **WHEN** an operator runs `ngpu node join --node-id mac-studio-0 --vram-mb 65536 --peer-addr 169.254.10.1 --rdma-device rdma_en2` and inspects `ngpu fleet`
- **THEN** `ngpu node join` SHALL pass `--peer-addr 169.254.10.1 --rdma-device rdma_en2` to `neargpu-node-agent standby` and `ngpu fleet` SHALL report the node's peer address and RDMA status

### Requirement: CLI Catalog Update and Delete Commands and Speculative Extra-Args
The `ngpu` CLI SHALL support `ngpu models update <id>`, `ngpu models delete <id>`, and `ngpu deployments delete <id>`, accept repeatable `--extra-arg`, `--spec-type draft-dflash2`, and `--spec-draft-sampling` flags, and upload model directories via `ngpu models push --file <dir>`.

#### Scenario: Updating a registered model's context length, draft-dflash2 config, and extraArgs via CLI
- **WHEN** an authenticated operator runs `ngpu models update qwen-coder --context-length 65536 --spec-type draft-dflash2 --spec-draft-s3-uri s3://inference-weights/dflash2.gguf --spec-draft-sampling probabilistic --extra-arg --reasoning-effort --extra-arg low`
- **THEN** the CLI SHALL call `PATCH /api/v1/models/qwen-coder` with the updated `engineConfig` and exit `0`

#### Scenario: Deleting deployments and models from the CLI
- **WHEN** an authenticated operator runs `ngpu deployments delete dep-old` followed by `ngpu models delete model-old`
- **THEN** the CLI SHALL call `DELETE /api/v1/deployments/dep-old` and `DELETE /api/v1/models/model-old` and report the deletions

### Requirement: CLI Splash Engine Selection
The `ngpu` CLI SHALL accept `--engine splash` on `ngpu models push` and `ngpu models update` (defaulting `--format` to `"gguf"` unless `--format safetensors` or an MLX directory is specified) and document `splash` alongside `llama-server`, `mistral-rs`, and `mlx` in CLI usage text and reference documentation.

#### Scenario: Registering and updating a Splash-backed model from the CLI
- **WHEN** an authenticated operator runs `ngpu models push --id qwen4-splash --engine splash --s3-uri s3://inference-weights/qwen4.gguf --skip-seed` or `ngpu models update qwen-coder --engine splash`
- **THEN** the CLI SHALL submit `engine: "splash"` to the Control Plane and exit `0`

### Requirement: Login Failure Reporting
When `ngpu login --name` falls back from a refused sign-in to a sign-up and that is refused as well, the CLI SHALL report both answers.

#### Scenario: Mistyped password on a closed control plane
- **WHEN** an operator runs `ngpu login` with `--name` and a wrong password against a control plane that creates no new accounts
- **THEN** the CLI SHALL exit non-zero and show that the email or password is wrong as well as that sign-up is closed

### Requirement: CLI Engine and Throughput Usage Inspection
The `ngpu usage` command SHALL accept optional `--engine <kind>` and `--provider <providerId>` filters, exclude zero-valued non-streaming `ttftMs` rows from average TTFT, and report cached prompt tokens, cache hit ratio, average prompt and generation `tok/s`, and observed engines in both human-readable and `--json` output.

#### Scenario: Inspecting filtered engine throughput and cache reuse from the CLI
- **WHEN** an operator runs `ngpu usage --model qwen-coder --engine splash --provider mac-studio` (with or without `--json`)
- **THEN** the CLI SHALL query `GET /api/v1/usage` with `modelId=qwen-coder&engine=splash&providerId=mac-studio` and display cached tokens, average streaming TTFT, average prompt and generation `tok/s`, and observed engine names

### Requirement: Fleet Output for Cloud Machines
`ngpu fleet` SHALL print every cloud machine with its provider, its ID at that provider, its instance type if the gateway knows it, its state (`starting`, `ready`, `reconnecting` or `deleting`), and what has gone wrong last: with its start while it is `starting`, or with its deletion.

#### Scenario: Finding a machine that cannot be deleted
- **WHEN** a provider keeps refusing to delete a machine and the operator runs `ngpu fleet`
- **THEN** the output SHALL name the provider, the machine's ID there, the state `deleting` and the last error, so that the operator can delete the machine by hand

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second, and the operator runs `ngpu fleet`
- **THEN** the line of the machine SHALL name the second instance type

#### Scenario: Seeing why a start takes so long
- **WHEN** a worker has reported that the storage refuses its key, and the operator runs `ngpu fleet` while the provider restarts the worker
- **THEN** the line of the machine SHALL contain the state `starting` and that report

### Requirement: CLI Fallback Instance Types
`ngpu deployments create` SHALL accept `--fallback-instance-types <type1,type2>`, and SHALL refuse it without `--instance-type`, because the default type would then be tried first. `ngpu deployments list` SHALL show the instance types of each deployment in their order.

#### Scenario: Creating a deployment with three GPUs
- **WHEN** an authenticated operator runs `ngpu deployments create --model qwen-coder --provider runpod-prod --instance-type "NVIDIA RTX A5000" --fallback-instance-types "NVIDIA GeForce RTX 4090,NVIDIA L40S"`
- **THEN** the CLI SHALL post `instanceType: "NVIDIA RTX A5000"` and `fallbackInstanceTypes: ["NVIDIA GeForce RTX 4090", "NVIDIA L40S"]`

#### Scenario: Fallbacks without a first choice
- **WHEN** an operator passes `--fallback-instance-types` without `--instance-type`
- **THEN** the CLI SHALL fail with an error that names `--instance-type`, and SHALL NOT create a deployment

### Requirement: Fleet Output for Failed Attempts
`ngpu fleet` SHALL print the failed attempts that the gateway lists, each with the model, the provider, the instance type, how long ago it was and the reason. It SHALL show control characters in them as text.

#### Scenario: Finding out why a model does not start
- **WHEN** a provider has refused every instance type of a deployment, and the operator runs `ngpu fleet`
- **THEN** the output SHALL name each type with the provider, the status and the provider's message

#### Scenario: A message with control characters
- **WHEN** a provider's message contains the character that begins a terminal command
- **THEN** the output SHALL contain the text `U+001B` in its place

### Requirement: Login for Every Catalog Command
`ngpu` SHALL send the operator's login with every call to a route under `/api/v1`, lists included. Without a login, it SHALL stop before the call with an error that names `ngpu login`. When the control plane refuses the login with HTTP `401`, `ngpu` SHALL say that the login has ended or is not valid there, and name `ngpu login`.

#### Scenario: Listing the models
- **WHEN** an operator has logged in and runs `ngpu models list`
- **THEN** the request SHALL carry the stored login as its bearer token

#### Scenario: No login yet
- **WHEN** someone runs `ngpu usage` without a login
- **THEN** the CLI SHALL exit non-zero, name `ngpu login`, and send nothing

#### Scenario: The login has ended
- **WHEN** an operator runs `ngpu deployments list` with a login that has run out
- **THEN** the CLI SHALL exit non-zero and tell the operator to run `ngpu login` again

### Requirement: Stored Secrets Go to Their Own Server
`ngpu` SHALL send the login in its configuration file only to the control plane whose address the file holds, and the cluster token in the file only to the gateway whose address the file holds. For another address, it SHALL act as if there were none, and say which address the stored one belongs to. A login or cluster token from a flag or an environment variable SHALL go to the address in use.

#### Scenario: The lists of another control plane
- **WHEN** an operator is logged in to `https://cp.example.com` and runs `ngpu models list --control-plane-url https://demo.example.org`
- **THEN** the CLI SHALL send nothing, and SHALL say that the stored login belongs to `https://cp.example.com`

#### Scenario: The fleet of another gateway
- **WHEN** the file holds a cluster token for `https://gw.example.com` and the operator runs `ngpu fleet --gateway-url https://demo.example.org`
- **THEN** the request SHALL NOT carry the token, and the CLI SHALL say where the stored one belongs

#### Scenario: A login from the command line
- **WHEN** an operator runs `ngpu models list --control-plane-url https://demo.example.org --token <login>`
- **THEN** the CLI SHALL send that login to `https://demo.example.org`

#### Scenario: Logging in with another gateway
- **WHEN** the file holds a cluster token for `https://gw.example.com`, and the operator runs `ngpu login` with `--gateway-url https://demo.example.org` and without `--cluster-token`
- **THEN** the file SHALL hold the new address without a cluster token

### Requirement: No Redirects in the CLI
`ngpu` SHALL NOT follow a redirect. It SHALL fail with an error that names the server to which the answer leads, because the next request could hand a login, a password, a provider's key or the cluster token to that server.

#### Scenario: Logging in at an address that has moved
- **WHEN** an operator runs `ngpu login`, and the address answers with status `307` and the address of another server
- **THEN** the password SHALL NOT be sent there, and the error SHALL name that server

#### Scenario: An address without encryption
- **WHEN** an operator passes `--control-plane-url http://cp.example.com`, and the server redirects to `https://cp.example.com`
- **THEN** the CLI SHALL exit non-zero, and the error SHALL name `https://cp.example.com`

### Requirement: Refusing What the CLI Does Not Understand
Before it sends or starts anything, `ngpu` SHALL refuse a flag that the command does not have, a flag without a value or with an empty one, a value for a flag that takes none, text where a number belongs, a fraction or a negative number where only a whole number fits, and words too many. The error SHALL name the flag or the word and, for an unknown flag, list the flags of the command. Values that begin with a dash SHALL stay possible.

#### Scenario: A mistyped flag
- **WHEN** an operator runs `ngpu keys create --name teammate --modles qwen`
- **THEN** no key SHALL be created, and the error SHALL name `--modles` and list `--models` among the flags of the command

#### Scenario: A flag of another command
- **WHEN** an operator runs `ngpu keys create --name teammate --model qwen`
- **THEN** no key SHALL be created, and the error SHALL name `--model`

#### Scenario: An empty value
- **WHEN** an operator runs `ngpu keys create` with `--models ""`, with `--models ,` or with `--models` as its last word
- **THEN** no key SHALL be created, and the error SHALL name `--models`

#### Scenario: A number with a unit
- **WHEN** an operator runs `ngpu deployments create` with `--idle-timeout 10m`
- **THEN** no deployment SHALL be created, and the error SHALL name `--idle-timeout` and `10m`

#### Scenario: Two keys at once
- **WHEN** an operator runs `ngpu keys revoke key-1 key-2`
- **THEN** the CLI SHALL revoke neither, and the error SHALL name `key-2`

#### Scenario: Flags for the engine
- **WHEN** an operator runs `ngpu models update qwen --extra-arg --reasoning-effort --extra-arg low`
- **THEN** the CLI SHALL store both words as arguments of the engine

### Requirement: Stored Text in the Terminal
Except with `--json`, `ngpu` SHALL show every character that a terminal obeys instead of printing as text, such as `U+001B`, wherever it prints something that others have stored or sent: names, addresses, engine settings, errors and answers. The tabs between the columns of a list SHALL stay.

#### Scenario: A provider's name with control characters
- **WHEN** the name of a provider contains the character that begins a terminal command, and an operator runs `ngpu providers list`
- **THEN** the output SHALL contain the text `U+001B` in its place, and one line for that provider

#### Scenario: An error with control characters
- **WHEN** the control plane refuses a request with a message that contains U+009B or U+202E
- **THEN** the CLI SHALL print `U+009B` or `U+202E` in its place

#### Scenario: A program reads the list
- **WHEN** the same list is read with `--json`
- **THEN** the output SHALL be valid JSON with the stored name, and nothing in it SHALL be replaced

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
