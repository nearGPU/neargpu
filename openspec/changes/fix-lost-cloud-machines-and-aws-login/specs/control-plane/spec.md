# Control Plane Specification Delta

## ADDED Requirements

### Requirement: Worker Leases From Creation to Deletion
`POST /internal/leases` SHALL accept a lease without an `inferenceBaseUrl` for a machine whose worker has not joined yet, and an optional `joinTokenHash`. The control plane SHALL keep a lease until `DELETE /internal/leases/:workerId` is called, also when its deployment is deleted before that.

#### Scenario: Recording a machine before its worker joins
- **WHEN** a lease is posted without an `inferenceBaseUrl`, and later again for the same `workerId` with one
- **THEN** `GET /internal/leases` SHALL return a single lease, at first with an empty `inferenceBaseUrl` and then with the worker's address

#### Scenario: Deleting a deployment while its machine runs
- **WHEN** a deployment is deleted while a lease refers to it
- **THEN** `GET /internal/leases` SHALL still return the lease with its provider record, and with `deploymentId: null`

#### Scenario: Starting on an existing database
- **WHEN** the control plane starts on a database in which deleting a deployment still deletes its leases
- **THEN** it SHALL change that and keep the existing leases
