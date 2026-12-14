# Spec Delta

## ADDED Requirements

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
