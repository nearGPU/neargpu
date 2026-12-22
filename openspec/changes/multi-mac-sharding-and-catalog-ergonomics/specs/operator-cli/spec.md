# Spec Delta

## ADDED Requirements

### Requirement: CLI Catalog Update and Delete Commands and Speculative Extra-Args
The `ngpu` CLI SHALL support `ngpu models update <id>`, `ngpu models delete <id>`, and `ngpu deployments delete <id>`, accept repeatable `--extra-arg`, `--spec-type draft-dflash2`, and `--spec-draft-sampling` flags, and upload model directories via `ngpu models push --file <dir>`.

#### Scenario: Updating a registered model's context length, draft-dflash2 config, and extraArgs via CLI
- **WHEN** an authenticated operator runs `ngpu models update qwen-coder --context-length 65536 --spec-type draft-dflash2 --spec-draft-s3-uri s3://inference-weights/dflash2.gguf --spec-draft-sampling probabilistic --extra-arg --reasoning-effort --extra-arg low`
- **THEN** the CLI SHALL call `PATCH /api/v1/models/qwen-coder` with the updated `engineConfig` and exit `0`

#### Scenario: Deleting deployments and models from the CLI
- **WHEN** an authenticated operator runs `ngpu deployments delete dep-old` followed by `ngpu models delete model-old`
- **THEN** the CLI SHALL call `DELETE /api/v1/deployments/dep-old` and `DELETE /api/v1/models/model-old` and report the deletions
