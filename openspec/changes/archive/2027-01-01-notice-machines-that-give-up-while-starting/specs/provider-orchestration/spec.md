# Spec Delta

## ADDED Requirements

### Requirement: State of a Machine
`status` SHALL tell apart whether a machine is there, has ended for good, or is not known to the provider (HTTP status `404`, or `InvalidInstanceID.NotFound` on EC2). No other answer SHALL count as the end of a machine. A RunPod pod that is `EXITED` SHALL count as ended only if its restart policy does not start it again.

#### Scenario: An instance that has shut itself down
- **WHEN** EC2 or the local AWS emulator answers that an instance is `shutting-down` or `terminated`
- **THEN** `status` SHALL report that the machine has ended

#### Scenario: A pod between two restarts
- **WHEN** RunPod answers that a pod is `EXITED` with exit code `1`, after one of three restarts
- **THEN** `status` SHALL NOT report that the machine has ended

#### Scenario: A pod without another restart
- **WHEN** RunPod answers that a pod is `EXITED` with exit code `1` after three of three restarts, or with exit code `0`
- **THEN** `status` SHALL report that the machine has ended

#### Scenario: A pod that has been deleted
- **WHEN** RunPod answers the question about a pod with status `404`
- **THEN** `status` SHALL report that the machine is not known, and SHALL NOT report a failure

#### Scenario: An answer that says nothing about the machine
- **WHEN** a provider answers with status `500`, or with a state that its driver does not know
- **THEN** `status` SHALL NOT report the machine as ended or as not known

### Requirement: What a Provider Says About a Machine
`status` SHALL return why a machine is in its state if the provider says so: the state reason on EC2, the fault on OpenStack, and on RunPod how often the container was restarted and its last exit code. It SHALL return nothing else from the answer, because RunPod's record of a pod contains the order with its storage keys and tokens.

#### Scenario: EC2 explains why an instance has ended
- **WHEN** EC2 reports an instance as `terminated` with the state reason `Client.VolumeLimitExceeded: Volume limit exceeded`
- **THEN** `status` SHALL report that the machine has ended, and return that text

#### Scenario: OpenStack finds no host
- **WHEN** OpenStack reports a server with the status `ERROR` and the fault `No valid host was found.`
- **THEN** `status` SHALL report that the machine has ended, and return that text

#### Scenario: A container that was killed
- **WHEN** RunPod reports a pod whose container was restarted twice and has last ended with exit code `137`
- **THEN** `status` SHALL return both numbers

#### Scenario: The answer contains the order
- **WHEN** RunPod's answer contains `WORKER_BOOTSTRAP_JSON` with a storage key in it
- **THEN** neither the result of `status` nor an error SHALL contain that key
