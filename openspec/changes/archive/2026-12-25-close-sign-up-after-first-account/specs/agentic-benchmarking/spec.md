# Spec Delta

## ADDED Requirements

### Requirement: Benchmark Accounts and Closed Control Planes
When no API key is supplied, the benchmark runner SHALL create its account with a random password that appears in no output, and SHALL stop with an error that names `--api-key` when the control plane creates no new accounts.

#### Scenario: Running against a closed control plane
- **WHEN** an operator runs `bun run bench` without `--api-key` against a control plane that answers the sign-up with HTTP `403`
- **THEN** the runner SHALL stop before the first task and say how to create a key with `ngpu keys create` and pass it with `--api-key` and `--api-key-id`

#### Scenario: Publishing a scorecard
- **WHEN** a scorecard with its run ID is published
- **THEN** the run ID SHALL NOT be enough to sign in as the account of that run
