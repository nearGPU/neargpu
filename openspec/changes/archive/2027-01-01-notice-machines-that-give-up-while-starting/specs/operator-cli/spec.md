# Spec Delta

## MODIFIED Requirements

### Requirement: Fleet Output for Cloud Machines
`ngpu fleet` SHALL print every cloud machine with its provider, its ID at that provider, its instance type if the gateway knows it, its state (`starting`, `ready`, `reconnecting` or `deleting`), and what has gone wrong last: with its start while it is `starting`, or with its deletion.

#### Scenario: Finding a machine that cannot be deleted
- **WHEN** a provider keeps refusing to delete a machine and the operator runs `ngpu fleet`
- **THEN** the output SHALL name the provider, the machine's ID there, the state `deleting` and the last error, so that the operator can delete the machine by hand

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second, and the operator runs `ngpu fleet`
- **THEN** the line of the machine SHALL name the second instance type

#### Scenario: Seeing why a start takes so long
- **WHEN** a worker has reported that the storage refuses its key, and the operator runs `ngpu fleet` while the provider restarts the worker
- **THEN** the line of the machine SHALL contain the state `starting` and that report
