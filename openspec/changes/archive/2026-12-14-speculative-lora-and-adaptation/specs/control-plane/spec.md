# Spec Delta

## ADDED Requirements

### Requirement: Speculative Decoding Configuration and LoRA Adapter Catalog
The control plane SHALL validate structured `speculativeDecoding` parameters inside `models.engine_config`, store `lora_adapters` records (`id`, `name`, `base_model_id`, `s3_uri`, `default_scale`) via `GET /api/v1/adapters`, `POST /api/v1/adapters`, and `DELETE /api/v1/adapters/:id`, and return resolved LoRA adapter S3 URIs and scale factors for deployments on `GET /internal/deployments/:modelId`.

#### Scenario: Resolving deployment topology with speculative decoding and LoRA adapters
- **WHEN** a model with `speculativeDecoding.mode: "ngram-mod"` and a deployment binding a registered LoRA adapter (`scale: 0.8`) are queried via `GET /internal/deployments/:modelId`
- **THEN** the control plane SHALL return the structured `speculativeDecoding` configuration on the model record and the resolved `{ id, s3Uri, scale: 0.8 }` entry in `loraAdapters`

### Requirement: Adaptation Job Ledger and Lifecycle Endpoints
The control plane SHALL persist `adaptation_jobs` records (`id`, `kind`, `base_model_id`, `dataset_s3_uri`, `output_s3_uri`, `target_quant`, `status`, `baseline_score_pct`, `candidate_score_pct`) via idempotent schema bootstrap and expose authenticated `GET /api/v1/jobs`, `POST /api/v1/jobs`, and `PATCH /api/v1/jobs/:id` routes.

#### Scenario: Creating and updating an adaptation job through completion and promotion
- **WHEN** an authenticated operator creates an `imatrix-quantize` job via `POST /api/v1/jobs` and subsequently updates its status and benchmark scores via `PATCH /api/v1/jobs/:id`
- **THEN** the control plane SHALL persist the updated job state and return it in `GET /api/v1/jobs`
