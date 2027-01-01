# agentic-benchmarking Specification

## Purpose
Provides an agentic benchmark runner that evaluates coding harnesses and Open-Weights model deployments across offline polyglot coding tasks and standardized SWE-bench datasets, producing `predictions.jsonl` artifacts and telemetry-attributed scorecards.

## Requirements

### Requirement: Pluggable Harness Execution Against Gateway
The benchmark runner SHALL execute coding tasks through configurable harness adapters (`agent-loop`, `opencode`, `pi`, and `fx`) pointed at the inference gateway using an isolated temporary workspace and a dedicated scoped `ngpu_sk_` API key per run.

#### Scenario: Running a task with the built-in tool loop or external CLI harness
- **WHEN** an operator invokes the benchmark CLI specifying a target model ID and harness adapter (`agent-loop` or `opencode`)
- **THEN** the runner SHALL materialize an isolated git repository at the task's base commit, run the harness against the gateway, and capture the resulting `git diff` as `model_patch`

### Requirement: Offline Polyglot Coding Suite
The benchmark runner SHALL ship a self-contained `local-polyglot` suite of TypeScript and Rust tasks that execute and grade 100% offline without external network requests.

#### Scenario: Grading offline polyglot tasks end-to-end
- **WHEN** the runner executes `--suite local-polyglot` against local `aws/aws-emulator` and a local GPU/CPU worker
- **THEN** it SHALL apply each generated `model_patch` and task verification tests in a clean temporary copy, run `bun test` or `rustc --test`, and classify each task as `resolved` or categorized failure (`empty_patch`, `apply_failed`, `test_failed`, `timeout`, `harness_error`)

### Requirement: SWE-bench Dataset Compatibility and Docker Evaluation
The benchmark runner SHALL ingest SWE-bench JSONL datasets (`SWE-bench_Verified`, `SWE-bench_Lite`, `SWE-bench_Multilingual`) with `--limit` and `--instance` filters, emit standard `predictions.jsonl` records, and optionally verify `FAIL_TO_PASS` and `PASS_TO_PASS` tests inside isolated Docker containers.

#### Scenario: Emitting SWE-bench predictions for a filtered dataset slice
- **WHEN** the runner executes `--suite swebench --dataset <path> --limit 5`
- **THEN** it SHALL evaluate at most 5 instances and write one `{ "instance_id", "model_name_or_path", "model_patch" }` JSON line per instance to `predictions.jsonl`

#### Scenario: Grading a SWE-bench patch inside an offline container
- **WHEN** `--docker-eval` is enabled for an instance with prebuilt evaluation image available locally
- **THEN** the runner SHALL invoke `docker run --network none`, apply `model_patch` and `test_patch`, run the evaluation test command, and mark the instance `resolved` only when both `FAIL_TO_PASS` and `PASS_TO_PASS` checks succeed

### Requirement: Telemetry-Attributed Benchmark Scorecards
Upon completing a benchmark run, the runner SHALL query the control plane model catalog and usage API for its run-scoped `apiKeyId` and write `scorecard.json` and `scorecard.md` summarizing `% Resolved`, failure taxonomy counts, catalog `engine` and `engineConfig`, observed `engineVersion`, prompt/completion/cached tokens, warm and overall `ttftMs`, cold-start latency, and prompt/generation `tok/s`.

#### Scenario: Joining benchmark task results with gateway streaming usage
- **WHEN** a benchmark run finishes executing streamed harness turns
- **THEN** `scorecard.json` and `scorecard.md` SHALL report non-zero `promptTokens` and `completionTokens` aggregated from the control plane usage ledger alongside `% Resolved`

#### Scenario: Attributing engine config, cached prompt tokens, warm TTFT, and throughput
- **WHEN** a benchmark run executes against a catalog model and the usage ledger records `engine`, `engineVersion`, `cachedTokens`, `promptTokPerSec`, and `generationTokPerSec`
- **THEN** `scorecard.json`, `scorecard.md`, and `compareScorecards` SHALL include the model's `engine` and `engineConfig`, `cachedTokens`, `cacheHitPct`, `avgWarmTtftMs`, `avgPromptTokPerSec`, and `avgGenerationTokPerSec` (and their baseline-to-candidate deltas)

### Requirement: Scorecard Regression Comparison and Promotion Gate
The benchmark runner SHALL support comparing a candidate `scorecard.json` against a baseline `scorecard.json` (both programmatically via `compareScorecards` and via CLI flags `--baseline <path>` and `--max-regression-pct <n>`), reporting `% Resolved` delta, per-instance regressions/improvements, TTFT delta, and token usage delta, and exiting non-zero when accuracy drops beyond the threshold.

#### Scenario: Failing the benchmark gate when a candidate regresses accuracy
- **WHEN** `bun run bench` (or `compareScorecards`) evaluates a candidate scorecard with `0%` resolved against a baseline scorecard with `50%` resolved and `--max-regression-pct 0`
- **THEN** the gate SHALL mark `passed: false`, list the regressed task IDs, and return a non-zero exit code

### Requirement: Provider-Targeted Benchmark Execution and Scorecard Attribution
The benchmark runner SHALL accept an optional `--provider <providerId>` flag, pin its per-run scoped API key (or target `model@provider` when using a caller-supplied key) so both built-in and external CLI harnesses evaluate against the chosen provider, and record `providerId` in `scorecard.json` and `scorecard.md`.

#### Scenario: Benchmarking a model on a specific GPU provider
- **WHEN** an operator runs `bun run bench --suite local-polyglot --harness opencode --model qwen-coder --provider local-aws-emulator`
- **THEN** the runner SHALL provision a run-scoped `ngpu_sk_` key pinned to `local-aws-emulator`, route every harness inference turn to `local-aws-emulator`, and include `providerId: "local-aws-emulator"` in `scorecard.json` and `scorecard.md`

### Requirement: Benchmark Accounts and Closed Control Planes
When no API key is supplied, the benchmark runner SHALL create its account with a random password that appears in no output, and SHALL stop with an error that names `--api-key` when the control plane creates no new accounts.

#### Scenario: Running against a closed control plane
- **WHEN** an operator runs `bun run bench` without `--api-key` against a control plane that answers the sign-up with HTTP `403`
- **THEN** the runner SHALL stop before the first task and say how to create a key with `ngpu keys create` and pass it with `--api-key` and `--api-key-id`

#### Scenario: Publishing a scorecard
- **WHEN** a scorecard with its run ID is published
- **THEN** the run ID SHALL NOT be enough to sign in as the account of that run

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

### Requirement: Login of the Benchmark Runner
The benchmark runner SHALL read the model's settings and the usage with a login: that of the account which it has created or, with `--api-key`, the one from `--token`, `NGPU_TOKEN` or the configuration file of `ngpu`. The one from the file SHALL go only to the control plane whose address the file holds. The runner SHALL check the login before the first task.

#### Scenario: A run on a closed control plane
- **WHEN** an operator has logged in with `ngpu login` and runs the benchmark at the same control plane with `--api-key` and `--api-key-id`
- **THEN** the scorecard SHALL contain the usage of that key

#### Scenario: No login for this control plane
- **WHEN** the runner gets `--api-key` and finds no login for the control plane, or the control plane refuses the login
- **THEN** it SHALL stop before the first task, with an error that names `ngpu login` and `--token`

#### Scenario: A control plane that creates accounts
- **WHEN** the runner starts without `--api-key` and creates its own account
- **THEN** it SHALL read the settings and the usage with the login of that account, without asking for another one
