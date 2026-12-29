# Inference Gateway Specification Delta

## ADDED Requirements

### Requirement: Engine, Cached-Token, and Throughput Usage Attribution
The gateway SHALL extract `cachedTokens`, `promptTokPerSec`, `generationTokPerSec`, `engine`, `engineVersion`, and `providerId` across streamed and non-streaming `/v1/chat/completions` and `/v1/messages` responses (preferring engine-reported timings and falling back to stream prefill and generation intervals), record `ttftMs: 0` on non-streaming responses, and send those fields to `/internal/usage`.

#### Scenario: Recording engine timings, cached prompt tokens, and build fingerprint on a stream
- **WHEN** a warm `llama-server` or `splash` worker streams `/v1/chat/completions` or `/v1/messages` reporting cached input tokens, prompt/generation `tok/s` (or multi-chunk stream deltas), and a `system_fingerprint` or `Server` header
- **THEN** the gateway SHALL post non-zero `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec` along with `engine`, `engineVersion`, and `providerId` to `/internal/usage`

#### Scenario: Separating non-streaming total latency from streaming TTFT
- **WHEN** a client sends a non-streaming (`stream: false`) request to `/v1/chat/completions` or `/v1/messages`
- **THEN** the gateway SHALL record the full request duration in `totalLatencyMs` and record `ttftMs: 0` in `/internal/usage`
