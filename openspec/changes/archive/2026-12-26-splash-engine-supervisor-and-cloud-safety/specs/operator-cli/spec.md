# Spec Delta

## ADDED Requirements

### Requirement: CLI Splash Engine Selection
The `ngpu` CLI SHALL accept `--engine splash` on `ngpu models push` and `ngpu models update` (defaulting `--format` to `"gguf"` unless `--format safetensors` or an MLX directory is specified) and document `splash` alongside `llama-server`, `mistral-rs`, and `mlx` in CLI usage text and reference documentation.

#### Scenario: Registering and updating a Splash-backed model from the CLI
- **WHEN** an authenticated operator runs `ngpu models push --id qwen4-splash --engine splash --s3-uri s3://inference-weights/qwen4.gguf --skip-seed` or `ngpu models update qwen-coder --engine splash`
- **THEN** the CLI SHALL submit `engine: "splash"` to the Control Plane and exit `0`
