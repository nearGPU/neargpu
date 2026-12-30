# Operator CLI Specification Delta

## ADDED Requirements

### Requirement: Fleet Output for Cloud Machines
`ngpu fleet` SHALL print every cloud machine with its provider, its ID at that provider and its state (`starting`, `ready`, `reconnecting` or `deleting`), and the last error of a deletion that has failed.

#### Scenario: Finding a machine that cannot be deleted
- **WHEN** a provider keeps refusing to delete a machine and the operator runs `ngpu fleet`
- **THEN** the output SHALL name the provider, the machine's ID there, the state `deleting` and the last error, so that the operator can delete the machine by hand
