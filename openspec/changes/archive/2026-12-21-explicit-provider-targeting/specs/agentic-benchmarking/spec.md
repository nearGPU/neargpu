# Spec Delta

## ADDED Requirements

### Requirement: Provider-Targeted Benchmark Execution and Scorecard Attribution
The benchmark runner SHALL accept an optional `--provider <providerId>` flag, pin its per-run scoped API key (or target `model@provider` when using a caller-supplied key) so both built-in and external CLI harnesses evaluate against the chosen provider, and record `providerId` in `scorecard.json` and `scorecard.md`.

#### Scenario: Benchmarking a model on a specific GPU provider
- **WHEN** an operator runs `bun run bench --suite local-polyglot --harness opencode --model qwen-coder --provider local-aws-emulator`
- **THEN** the runner SHALL provision a run-scoped `ngpu_sk_` key pinned to `local-aws-emulator`, route every harness inference turn to `local-aws-emulator`, and include `providerId: "local-aws-emulator"` in `scorecard.json` and `scorecard.md`
