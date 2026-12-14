# model-adaptation Specification

## Purpose

Executes ephemeral domain-calibrated importance-matrix quantization (`llama-imatrix` + `llama-quantize`) and fine-tuning (`llama-finetune`) jobs against S3/R2 weight artifacts and gates candidate model or adapter promotion on benchmark scorecards.

## Requirements

### Requirement: Ephemeral Importance-Matrix Quantization Jobs
The worker node agent SHALL execute one-shot `imatrix-quantize` jobs that pull base `.gguf` weights and a calibration text corpus from S3 or local disk, generate an importance matrix via `llama-imatrix`, quantize tensors via `llama-quantize --imatrix`, and upload the sharded quantized `.gguf` artifact and manifest to the target `s3://` destination.

#### Scenario: Running an offline imatrix quantization job into emulated S3
- **WHEN** `neargpu-node-agent run-job` executes an `imatrix-quantize` payload referencing a base `.gguf` in S3, a calibration corpus, and a target quantization type (such as `Q4_K_M` or `Q4_0`)
- **THEN** the worker SHALL produce the calibrated importance matrix, write the quantized `.gguf` output, and upload all shards plus `.manifest.json` to `outputS3Uri`

### Requirement: Ephemeral Fine-Tuning Jobs
The worker node agent SHALL execute one-shot `finetune` jobs that pull base `.gguf` weights and a training corpus from S3 or local disk, invoke `llama-finetune` with configured epochs and learning rate, and upload the adapted output artifact and manifest to the target `s3://` destination.

#### Scenario: Running a fine-tuning job and uploading adapted weights to S3
- **WHEN** `neargpu-node-agent run-job` executes a `finetune` payload specifying base model S3 URI, training corpus, epochs, and `outputS3Uri`
- **THEN** the worker SHALL run `llama-finetune` to completion and upload the resulting artifact and `.manifest.json` to `outputS3Uri`

### Requirement: Benchmark-Gated Candidate Promotion
Before promoting an adapted quantization, fine-tuned weight artifact, LoRA deployment, or speculative decoding configuration, the system SHALL compare a candidate benchmark scorecard against a baseline scorecard and reject promotion whenever `% Resolved` regresses beyond the configured tolerance.

#### Scenario: Promoting a candidate that preserves accuracy and improves speed
- **WHEN** an operator evaluates a candidate deployment against a baseline scorecard with `--max-regression-pct 0` and the candidate achieves equal or higher `% Resolved`
- **THEN** the promotion gate SHALL pass, record the accuracy and TTFT/token deltas, and mark the adaptation job or candidate configuration eligible for promotion
