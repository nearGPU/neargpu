# Spec Delta

## ADDED Requirements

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
