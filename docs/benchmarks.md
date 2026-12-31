# Agentic & SWE-bench Evaluation Guide (`@neargpu/bench`)

`@neargpu/bench` (`bun run bench`) is an agentic benchmark runner that evaluates Open-Weights models, quantizations, and coding harnesses (`agent-loop`, `opencode`, `pi`, `fx`) directly through the scale-to-zero Rust Gateway (`crates/gateway`).

Every run automatically issues a dedicated per-run scoped `ngpu_sk_...` API key on the Control Plane (`POST /api/v1/keys`), snapshots the target model's catalog `engine` and `engineConfig` (`contextLength`, propagating it into `opencode`, `pi`, and `fx` harness configs), and queries `GET /api/v1/usage?apiKeyId=<id>` on completion—joining ground-truth compiler/test outcomes (`% Resolved`) with exact **streamed prompt tokens, cached prompt tokens (`cachedTokens`), completion tokens, warm and overall TTFT (`avgWarmTtftMs` / `avgTtftMs`), prompt and generation `tok/s`, and cold-start latency (`coldStartMs`)**.

To issue that key, a run signs up an account of its own. A hosted Control Plane creates no new accounts, so log in, create the key yourself, and pass it with `--api-key` and `--api-key-id`:

```bash
bun run ngpu login --control-plane-url https://cp.example.com --gateway-url https://gw.example.com \
  --email ops@example.com --password "<password>"
bun run ngpu keys create --name bench --models qwen3-coder-30b   # prints the key and its id
```

Such a run also needs your login, because an API key can't read the model's settings or the usage. It takes the one that `ngpu login` has stored, if that login is for the same Control Plane as `--control-plane-url`. Without `ngpu login`, for example in CI, pass a login with `--token` or in `NGPU_TOKEN`. The run checks the login before its first task, and the programs that a task starts don't get it in their environment.

---

## 1. Fast Offline Polyglot Suite (`--suite local-polyglot`)

`local-polyglot` ships self-contained **TypeScript** (`bun test`) and **Rust** (`rustc --test`) bugfix tasks with holdout verification tests that run 100% offline in seconds/minutes on Apple Silicon Metal or cloud CUDA GPUs:

```bash
# Built-in streaming OpenAI tool-calling loop (`list_files`, `read_file`, `edit_file`, `write_file`)
bun run bench --suite local-polyglot --harness agent-loop --model qwen-coder

# Evaluate OpenCode CLI end-to-end against the same deployment
bun run bench --suite local-polyglot --harness opencode --model qwen-coder

# Evaluate Pi or fx harnesses
bun run bench --suite local-polyglot --harness pi --model qwen-coder
bun run bench --suite local-polyglot --harness fx --model qwen-coder

# Compare the exact same catalog model on a standby Mac vs cloud GPU via --provider
bun run bench --suite local-polyglot --harness opencode --model qwen-coder --provider mac-studio
bun run bench --suite local-polyglot --harness opencode --model qwen-coder --provider runpod-prod
```

---

## 2. Running SWE-bench (`Verified`, `Lite`, `Multilingual`)

`@neargpu/bench` ingests standard SWE-bench JSONL files (`instance_id`, `repo`, `base_commit`, `problem_statement`, `test_patch`, `FAIL_TO_PASS`, `PASS_TO_PASS`) and writes SWE-bench-compliant `predictions.jsonl` (`{ instance_id, model_name_or_path, model_patch }`).

### Step A — Rollout / `predictions.jsonl` Slice

```bash
bun run bench \
  --suite swebench \
  --dataset ./datasets/swe-bench-multilingual.jsonl \
  --limit 25 \
  --harness opencode \
  --model qwen3-coder-30b \
  --gateway-url https://gw.example.com \
  --control-plane-url https://cp.example.com \
  --api-key "<ngpu_sk_...>" \
  --api-key-id "<id>" \
  --out-dir .data/bench/qwen3-30b-sweb25
```

Filter specific GitHub issues during debugging with `--instance`:

```bash
bun run bench \
  --suite swebench \
  --dataset ./datasets/swe-bench-verified.jsonl \
  --instance django__django-11099,astropy__astropy-14995 \
  --harness opencode \
  --model qwen-coder
```

### Step B — Isolated Container Verification (`--docker-eval`)

When prebuilt SWE-bench evaluation images (`sweb.eval.<arm64|x86_64>.<instance_id>:latest`, or per-row `docker_image`) are available locally, pass `--docker-eval` to verify `model_patch` + `test_patch` inside network-isolated containers (`docker run --rm --network none`):

```bash
bun run bench \
  --suite swebench \
  --dataset ./datasets/swe-bench-verified.jsonl \
  --limit 10 \
  --docker-eval \
  --harness opencode \
  --model qwen3-coder-30b
```

---

## 2.5. Multi-Stream Recorded-Session Replay (`--suite session-replay`)

To compare inference engines (`llama-server`, `splash`, `mlx`, `mistral-rs`) side-by-side under multi-turn prefix reuse and concurrent request batching (`1`, `2`, and `4` parallel streams), run `--suite session-replay`:

```bash
# Built-in 3-turn coding session across 1, 2, and 4 concurrent streams
bun run bench --suite session-replay --streams 1,2,4 --model qwen-coder --out-dir .data/bench/llama-replay

# Replay the identical session against a Splash deployment and compare scorecards
bun run bench \
  --suite session-replay \
  --streams 1,2,4 \
  --model qwen-coder-splash \
  --baseline .data/bench/llama-replay/scorecard.json \
  --out-dir .data/bench/splash-replay

# Replay a custom recorded multi-turn session or transcript JSON
bun run bench \
  --suite session-replay \
  --session ./sessions/agent-128k-session.json \
  --streams 1,2,4 \
  --model qwen-coder-splash
```

Each `session-replay` run writes `replay.json` alongside `scorecard.json` and `scorecard.md`, recording per-tier `coldTtftMs`, `avgWarmTtftMs`, `p50WarmTtftMs`, `cachedTokens`, `cacheHitPct`, `avgPromptTokPerSec`, per-stream `avgGenerationTokPerSec`, and aggregate `clusterGenerationTokPerSec`.

---

## 3. Output Artifacts (`predictions.jsonl`, `scorecard.json`, `scorecard.md`, `replay.json`)

Each run writes artifacts into `--out-dir` (default `.data/bench/run-<timestamp>/`):

1. **`predictions.jsonl`**: Standard one-JSON-object-per-line SWE-bench predictions (`instance_id`, `model_name_or_path`, `model_patch`), directly compatible with upstream SWE-bench leaderboard tools if external cross-checking is ever needed.
2. **`scorecard.json`**: Machine-readable results including optional targeted `providerId`, catalog `engine`, `engineVersion`, and `engineConfig`, `passRatePct`, `failureTaxonomy` (`empty_patch`, `apply_failed`, `test_failed`, `timeout`, `harness_error`), `telemetry` (`promptTokens`, `cachedTokens`, `cacheHitPct`, `completionTokens`, `totalTokens`, `avgTtftMs`, `avgWarmTtftMs`, `avgPromptTokPerSec`, `avgGenerationTokPerSec`, `maxColdStartMs`), optional `sessionReplay`, and per-instance `durationMs` and `turns`.
3. **`scorecard.md`**: Human-readable Markdown report ready to paste into PRs or model comparison logs.
4. **`replay.json`** (`--suite session-replay`): Per-concurrency-tier latency, KV-cache hit ratio, and per-stream vs cluster-wide `tok/s` breakdown.

---

## 4. Baseline-vs-Candidate Regression & Promotion Gate (`--baseline`)

Before promoting a domain-calibrated `imatrix` quantization, a fine-tuned `.gguf` artifact, a mounted LoRA adapter, or a speculative decoding configuration (`ngram-mod` / `draft-eagle3`), pass `--baseline <scorecard.json>` and `--max-regression-pct <n>` (default `0`) to enforce non-regression on `% Resolved`:

```bash
# 1. Capture baseline scorecard on the current production deployment
bun run bench \
  --suite local-polyglot \
  --harness agent-loop \
  --model qwen-coder \
  --out-dir .data/bench/baseline

# 2. Evaluate candidate deployment (e.g. imatrix Q4_K_M + ngram-mod speculative decoding)
#    Exits non-zero (1) if % Resolved drops below baseline - max-regression-pct
bun run bench \
  --suite local-polyglot \
  --harness agent-loop \
  --model qwen-coder-candidate \
  --baseline .data/bench/baseline/scorecard.json \
  --max-regression-pct 0 \
  --out-dir .data/bench/candidate
```

You can also compare two existing `scorecard.json` artifacts offline without running a new rollout:

```bash
bun run bench \
  --baseline .data/bench/baseline/scorecard.json \
  --candidate .data/bench/candidate/scorecard.json \
  --max-regression-pct 0 \
  --out-dir .data/bench/gate-report
```

When `--baseline` is provided, `@neargpu/bench` writes `comparison.json` and `comparison.md` containing:

- `passed` (`candidatePassRatePct >= baselinePassRatePct - maxRegressionPct`)
- `passRateDeltaPct`, `newlyResolved`, and `regressedInstances`
- `ttftDeltaMs`, `warmTtftDeltaMs`, `coldStartDeltaMs`, `promptTokPerSecDelta`, `generationTokPerSecDelta`, `cachedTokensDelta`, `cacheHitPctDelta`, `promptTokensDelta`, `completionTokensDelta`, and `totalTokensDelta`

---

## 5. CLI Options Reference

| Flag                   | Default                 | Description                                                                                                  |
| :--------------------- | :---------------------- | :----------------------------------------------------------------------------------------------------------- |
| `--suite`              | `local-polyglot`        | `local-polyglot` (built-in TS + Rust tasks), `swebench`, or `session-replay`                                 |
| `--harness`            | `agent-loop`            | `agent-loop`, `opencode`, `pi`, or `fx`                                                                      |
| `--model`              | `qwen-coder`            | Target model ID registered on the Control Plane & Gateway                                                    |
| `--provider`           | —                       | Optional target compute provider ID (pins the per-run scoped API key and records `providerId` in scorecards) |
| `--context-length`     | catalog / `32768`       | Override model context window written to external CLI harness configs (`opencode`, `pi`, `fx`)               |
| `--streams`            | `1,2,4`                 | Comma-separated concurrency tiers for `--suite session-replay`                                               |
| `--session`            | built-in 3-turn fixture | Path to recorded multi-turn session or transcript `.json` for `--suite session-replay`                       |
| `--gateway-url`        | `http://127.0.0.1:8080` | Scale-to-zero Gateway base URL                                                                               |
| `--control-plane-url`  | `http://127.0.0.1:3001` | Control Plane base URL (for scoped key provisioning & `/api/v1/usage`)                                       |
| `--api-key`            | —                       | Existing `ngpu_sk_...` key to use instead of issuing one, as a hosted Control Plane requires                 |
| `--api-key-id`         | —                       | ID of that key, so that the scorecard counts only this key's usage                                           |
| `--token`              | the stored login        | Operator login for a run with `--api-key`. It comes before `NGPU_TOKEN`, and both before the stored login    |
| `--dataset`            | —                       | Path to SWE-bench `.jsonl` file (required when `--suite swebench`)                                           |
| `--limit`              | all tasks               | Maximum number of tasks to evaluate                                                                          |
| `--instance`           | —                       | Comma-separated `instance_id` allowlist                                                                      |
| `--docker-eval`        | `false`                 | Grade SWE-bench patches inside `docker run --rm --network none` containers                                   |
| `--repo-cache-dir`     | —                       | Optional directory of pre-cloned git repositories (`<org>__<repo>`) for offline SWE-bench checkouts          |
| `--timeout-sec`        | `180`                   | Per-task harness execution timeout in seconds                                                                |
| `--max-turns`          | `8`                     | Max tool-calling turns for `--harness agent-loop`                                                            |
| `--baseline`           | —                       | Baseline `scorecard.json` path for accuracy regression gating                                                |
| `--candidate`          | —                       | Existing candidate `scorecard.json` path for offline gate evaluation                                         |
| `--max-regression-pct` | `0`                     | Maximum allowed `% Resolved` drop relative to `--baseline`                                                   |
| `--out-dir`            | `.data/bench/run-<ts>`  | Output directory for `predictions.jsonl`, `scorecard.json`, `scorecard.md`, and optional `comparison.*`      |
