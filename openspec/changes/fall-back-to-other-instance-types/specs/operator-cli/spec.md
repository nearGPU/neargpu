# Spec Delta

## ADDED Requirements

### Requirement: CLI Fallback Instance Types
`ngpu deployments create` SHALL accept `--fallback-instance-types <type1,type2>`, and SHALL refuse it without `--instance-type`, because the default type would then be tried first. `ngpu deployments list` SHALL show the instance types of each deployment in their order.

#### Scenario: Creating a deployment with three GPUs
- **WHEN** an authenticated operator runs `ngpu deployments create --model qwen-coder --provider runpod-prod --instance-type "NVIDIA RTX A5000" --fallback-instance-types "NVIDIA GeForce RTX 4090,NVIDIA L40S"`
- **THEN** the CLI SHALL post `instanceType: "NVIDIA RTX A5000"` and `fallbackInstanceTypes: ["NVIDIA GeForce RTX 4090", "NVIDIA L40S"]`

#### Scenario: Fallbacks without a first choice
- **WHEN** an operator passes `--fallback-instance-types` without `--instance-type`
- **THEN** the CLI SHALL fail with an error that names `--instance-type`, and SHALL NOT create a deployment

### Requirement: Fleet Output for Failed Attempts
`ngpu fleet` SHALL print the failed attempts that the gateway lists, each with the model, the provider, the instance type, how long ago it was and the reason. It SHALL show control characters in them as text.

#### Scenario: Finding out why a model does not start
- **WHEN** a provider has refused every instance type of a deployment, and the operator runs `ngpu fleet`
- **THEN** the output SHALL name each type with the provider, the status and the provider's message

#### Scenario: A message with control characters
- **WHEN** a provider's message contains the character that begins a terminal command
- **THEN** the output SHALL contain the text `U+001B` in its place

## MODIFIED Requirements

### Requirement: Fleet Output for Cloud Machines
`ngpu fleet` SHALL print every cloud machine with its provider, its ID at that provider, its instance type if the gateway knows it, its state (`starting`, `ready`, `reconnecting` or `deleting`), and the last error of a deletion that has failed.

#### Scenario: Finding a machine that cannot be deleted
- **WHEN** a provider keeps refusing to delete a machine and the operator runs `ngpu fleet`
- **THEN** the output SHALL name the provider, the machine's ID there, the state `deleting` and the last error, so that the operator can delete the machine by hand

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second, and the operator runs `ngpu fleet`
- **THEN** the line of the machine SHALL name the second instance type
