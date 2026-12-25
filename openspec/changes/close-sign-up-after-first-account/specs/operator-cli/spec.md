# Spec Delta

## ADDED Requirements

### Requirement: Login Failure Reporting
When `ngpu login --name` falls back from a refused sign-in to a sign-up and that is refused as well, the CLI SHALL report both answers.

#### Scenario: Mistyped password on a closed control plane
- **WHEN** an operator runs `ngpu login` with `--name` and a wrong password against a control plane that creates no new accounts
- **THEN** the CLI SHALL exit non-zero and show that the email or password is wrong as well as that sign-up is closed
