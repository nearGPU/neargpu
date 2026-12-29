# Operator CLI Specification Delta

## ADDED Requirements

### Requirement: CLI Engine and Throughput Usage Inspection
The `ngpu usage` command SHALL accept optional `--engine <kind>` and `--provider <providerId>` filters, exclude zero-valued non-streaming `ttftMs` rows from average TTFT, and report cached prompt tokens, cache hit ratio, average prompt and generation `tok/s`, and observed engines in both human-readable and `--json` output.

#### Scenario: Inspecting filtered engine throughput and cache reuse from the CLI
- **WHEN** an operator runs `ngpu usage --model qwen-coder --engine splash --provider mac-studio` (with or without `--json`)
- **THEN** the CLI SHALL query `GET /api/v1/usage` with `modelId=qwen-coder&engine=splash&providerId=mac-studio` and display cached tokens, average streaming TTFT, average prompt and generation `tok/s`, and observed engine names
