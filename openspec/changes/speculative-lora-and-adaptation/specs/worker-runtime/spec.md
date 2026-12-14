# Spec Delta

## ADDED Requirements

### Requirement: Speculative Decoding Argument Translation and Draft Sync
When `engine_config.speculative_decoding` is configured on a `llama-server` bootstrap payload, `neargpu-node-agent` SHALL pass the matching `--spec-type` and N-gram or draft-token flags (`--spec-ngram-mod-n-min`, `--spec-ngram-mod-n-max`, `--spec-ngram-mod-n-match`, or `--spec-draft-n-max`), synchronizing any referenced `draft_model_s3_uri` into the local weight cache first.

#### Scenario: Launching llama-server with zero-draft N-gram speculative decoding
- **WHEN** `neargpu-node-agent` starts `llama-server` with `speculativeDecoding: { mode: "ngram-mod", nMin: 16, nMax: 48, nMatch: 12 }`
- **THEN** it SHALL launch `llama-server` with `--spec-type ngram-mod --spec-ngram-mod-n-min 16 --spec-ngram-mod-n-max 48 --spec-ngram-mod-n-match 12` and pass `/health` before registering ready

### Requirement: S3 LoRA Adapter Synchronization and Scaled Mounting
When `bootstrap.lora_adapters` is non-empty, `neargpu-node-agent` (across direct, ephemeral tunnel, and `standby` modes) SHALL pull and cache each adapter `.gguf` from S3-compatible storage and pass `--lora-scaled <local_path>:<scale>,...` when starting `llama-server`.

#### Scenario: Syncing and mounting a LoRA adapter on worker startup
- **WHEN** a worker boots with a `WorkerBootstrapPayload` containing a LoRA adapter `{ id: "repo-style", s3Uri: "s3://inference-weights/adapters/repo-style.gguf", scale: 0.75 }`
- **THEN** `neargpu-node-agent` SHALL verify or pull the adapter shards into its cache directory and pass `--lora-scaled <cached_adapter_path>:0.75` to `llama-server`
