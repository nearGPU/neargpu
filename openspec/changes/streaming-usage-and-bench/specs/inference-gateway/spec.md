# Spec Delta

## ADDED Requirements

### Requirement: Streaming SSE Token and TTFT Telemetry
For streamed responses (`stream: true`) on `/v1/chat/completions` and `/v1/messages`, the gateway SHALL ensure upstream usage reporting is enabled, inspect SSE `data:` chunks in flight without buffering the full stream, extract `promptTokens`, `completionTokens`, and `ttftMs` (elapsed milliseconds until the first token or tool-call delta), and post those metrics to `/internal/usage`.

#### Scenario: Extracting usage and TTFT from an OpenAI streaming chat completion
- **WHEN** a coding harness sends `POST /v1/chat/completions` with `stream: true` without specifying `stream_options`
- **THEN** the gateway SHALL inject `stream_options.include_usage = true` upstream, stream chunks directly to the client, and record non-zero `promptTokens`, `completionTokens`, and `ttftMs` in `/internal/usage` once the stream finishes

#### Scenario: Extracting usage from an Anthropic Messages SSE stream
- **WHEN** a client sends `POST /v1/messages` with `stream: true`
- **THEN** the gateway SHALL parse `input_tokens` from `message_start` and `output_tokens` from `message_delta` SSE frames and record them alongside `ttftMs` in `/internal/usage`
