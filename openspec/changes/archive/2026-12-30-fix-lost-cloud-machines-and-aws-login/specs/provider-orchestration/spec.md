# Provider Orchestration Specification Delta

## ADDED Requirements

### Requirement: Time Limit for Provider Calls
Every request that a driver sends to a provider's API SHALL fail when no complete answer has arrived after 30 seconds.

#### Scenario: A provider accepts the connection and stays silent
- **WHEN** a provider's API accepts a request to delete a machine and never answers
- **THEN** the call SHALL fail after 30 seconds, for every driver

### Requirement: Outcome of a Deletion
`terminate` SHALL tell apart three outcomes: the provider accepted the deletion, the provider does not know the machine (HTTP status `404`, or `InvalidInstanceID.NotFound` on EC2), and the call failed.

#### Scenario: Deleting a machine twice
- **WHEN** a RunPod pod that has already been deleted is deleted again, and the API answers with status `404`
- **THEN** `terminate` SHALL report that the machine is not known, and SHALL NOT report a failure

### Requirement: Create Calls Whose Answer Is Lost
When a create call to RunPod or EC2 ends without a clear answer, because of a timeout, a broken connection or a server error, the driver SHALL repeat it up to twice with the same idempotency key, so that the provider returns the machine it has already created instead of creating a second one.

#### Scenario: The answer to a RunPod create call is lost
- **WHEN** RunPod creates a pod, but the driver receives status `502`
- **THEN** the driver SHALL send the same body with the same `Idempotency-Key` again and return the ID of the pod that exists

#### Scenario: The provider refuses the request
- **WHEN** a create call is answered with status `400`, `401` or `409`
- **THEN** the driver SHALL report the failure without repeating the call

### Requirement: Machines End With Their Worker
A RunPod pod and an EC2 instance SHALL be set up so that the provider deletes the machine, without a call from the gateway, once the worker on it has ended for good.

#### Scenario: Creating a RunPod pod
- **WHEN** the driver creates a pod
- **THEN** the payload SHALL contain `restarts` with `policy: "ON_FAILURE"`, `max: 3` and `terminateOnExit: true`

#### Scenario: Creating an EC2 instance
- **WHEN** the driver starts an instance
- **THEN** the request SHALL set the instance-initiated shutdown behavior to `terminate`, and the boot script SHALL shut the instance down when the worker has ended or could not be started

### Requirement: EC2 Login Without Storage Keys
The EC2 driver SHALL log in with the provider's AWS keys or, when it has none, with the AWS credentials of the gateway's environment. It SHALL NOT use storage keys (`s3AccessKeyId` and `s3SecretAccessKey`) for EC2.

#### Scenario: An AWS role next to R2 storage keys
- **WHEN** the gateway runs with an AWS role, and the provider has R2 storage keys but no AWS keys
- **THEN** EC2 calls SHALL be signed with the role, and the worker SHALL still receive the R2 keys for its download

#### Scenario: The local emulator with storage keys only
- **WHEN** a provider points to the local AWS emulator and has storage keys but no AWS keys
- **THEN** EC2 calls SHALL be signed with the emulator's own credentials
