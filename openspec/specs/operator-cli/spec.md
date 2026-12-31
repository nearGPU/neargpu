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
`ngpu fleet` SHALL print every cloud machine with its provider, its ID at that provider, its instance type if the gateway knows it, its state (`starting`, `ready`, `reconnecting` or `deleting`), and the last error of a deletion that has failed.

#### Scenario: Finding a machine that cannot be deleted
- **WHEN** a provider keeps refusing to delete a machine and the operator runs `ngpu fleet`
- **THEN** the output SHALL name the provider, the machine's ID there, the state `deleting` and the last error, so that the operator can delete the machine by hand

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second, and the operator runs `ngpu fleet`
- **THEN** the line of the machine SHALL name the second instance type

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
