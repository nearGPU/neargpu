# Agentic Benchmarking Specification Delta

## MODIFIED Requirements

### Requirement: Telemetry-Attributed Benchmark Scorecards
Upon completing a benchmark run, the runner SHALL query the control plane model catalog and usage API for its run-scoped `apiKeyId` and write `scorecard.json` and `scorecard.md` summarizing `% Resolved`, failure taxonomy counts, catalog `engine` and `engineConfig`, observed `engineVersion`, prompt/completion/cached tokens, warm and overall `ttftMs`, cold-start latency, and prompt/generation `tok/s`.

#### Scenario: Joining benchmark task results with gateway streaming usage
- **WHEN** a benchmark run finishes executing streamed harness turns
- **THEN** `scorecard.json` and `scorecard.md` SHALL report non-zero `promptTokens` and `completionTokens` aggregated from the control plane usage ledger alongside `% Resolved`

#### Scenario: Attributing engine config, cached prompt tokens, warm TTFT, and throughput
- **WHEN** a benchmark run executes against a catalog model and the usage ledger records `engine`, `engineVersion`, `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec`
- **THEN** `scorecard.json`, `scorecard.md`, and `compareScorecards` SHALL include the model's `engine` and `engineConfig`, `cachedTokens`, `cacheHitPct`, `avgWarmTtftMs`, `avgPromptTokPerSec`, and `avgGenerationTokPerSec` (and their baseline-to-candidate deltas)

## ADDED Requirements

### Requirement: Dynamic Harness Context Window Configuration
When configuring external CLI harnesses (`opencode`, `pi`, and `fx`), the benchmark runner SHALL use an explicit `--context-length <tokens>` override or the target model's catalog `engineConfig.contextLength` from `GET /api/v1/models`, falling back to `32768` only when neither is available.

#### Scenario: Propagating a 128K catalog context window to external CLI harness configs
- **WHEN** a model is registered on the control plane with `engineConfig.contextLength: 131072` and an operator runs `bun run bench` with `opencode`, `pi`, or `fx` without `--context-length`
- **THEN** the generated temporary harness configuration file SHALL set the model context window to `131072` instead of `32768`

### Requirement: Multi-Stream Recorded-Session Replay Suite
The benchmark runner SHALL support `--suite session-replay` with configurable concurrency tiers (`--streams <n1,n2,...>`, defaulting to `1,2,4`) and an optional `--session <path>` fixture (defaulting to a built-in multi-turn coding session), replaying the streamed session across each tier and writing per-tier cold/warm TTFT, cached tokens, and prompt/generation `tok/s` to `replay.json` and `scorecard.md`.

#### Scenario: Replaying a multi-turn coding session across 1, 2, and 4 concurrent streams offline
- **WHEN** an operator runs `bun run bench --suite session-replay --streams 1,2,4 --model qwen-coder` against an offline or local gateway deployment
- **THEN** the runner SHALL execute all turns of the session across `1`, `2`, and `4` concurrent streams, verify every streamed turn completes without HTTP or SSE error, and write per-tier TTFT, cached-token, per-stream `tok/s`, and aggregate cluster `tok/s` summaries to `replay.json`, `scorecard.json`, and `scorecard.md`
