# Spec Delta

## ADDED Requirements

### Requirement: Scorecard Regression Comparison and Promotion Gate
The benchmark runner SHALL support comparing a candidate `scorecard.json` against a baseline `scorecard.json` (both programmatically via `compareScorecards` and via CLI flags `--baseline <path>` and `--max-regression-pct <n>`), reporting `% Resolved` delta, per-instance regressions/improvements, TTFT delta, and token usage delta, and exiting non-zero when accuracy drops beyond the threshold.

#### Scenario: Failing the benchmark gate when a candidate regresses accuracy
- **WHEN** `bun run bench` (or `compareScorecards`) evaluates a candidate scorecard with `0%` resolved against a baseline scorecard with `50%` resolved and `--max-regression-pct 0`
- **THEN** the gate SHALL mark `passed: false`, list the regressed task IDs, and return a non-zero exit code
