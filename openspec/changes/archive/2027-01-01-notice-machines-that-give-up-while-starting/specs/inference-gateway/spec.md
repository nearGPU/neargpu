# Spec Delta

## ADDED Requirements

### Requirement: Machines That End Before Their Worker Has Joined
While the worker of a rented machine has not joined, the gateway SHALL ask the provider for its state 2 seconds after the order, then every 10 seconds, and after failed calls at least once a minute. It SHALL give the machine up when two answers in a row say that it has ended or is not known. "Not known" SHALL count only if the provider has known it before, or if the order was at least five minutes ago. No other answer and no failed call SHALL end the start.

#### Scenario: A worker fails for good
- **WHEN** a request waits for a machine, and RunPod deletes the pod because its worker has failed four times
- **THEN** the gateway SHALL fail the request within 30 seconds after that, even if `WORKER_JOIN_TIMEOUT_SEC` is `900`
- **AND** the next request SHALL order a new machine

#### Scenario: A worker fails for good within seconds
- **WHEN** RunPod has deleted a pod 6 seconds after the order, because its worker has failed four times at once
- **THEN** the gateway SHALL fail the waiting request within 30 seconds after that

#### Scenario: A provider accepts an order and cannot deliver
- **WHEN** OpenStack accepts an order and then reports the server with the status `ERROR`
- **THEN** the gateway SHALL give the start up, and SHALL ask the provider to delete the machine until that is confirmed

#### Scenario: The provider does not know a new machine yet
- **WHEN** the first answers after an order are "not found", and the worker joins two minutes later
- **THEN** that worker SHALL answer the waiting request

#### Scenario: The provider cannot be asked
- **WHEN** every question about a machine fails, because the provider's API is out of order
- **THEN** the gateway SHALL wait for the worker until `WORKER_JOIN_TIMEOUT_SEC` is over

#### Scenario: A worker joins while the gateway draws its conclusion
- **WHEN** the worker joins after the second answer, but before the gateway has given the machine up
- **THEN** the machine SHALL stay, and its worker SHALL answer the waiting request

#### Scenario: A worker fails on an emulated machine
- **WHEN** the local worker of an emulated EC2 instance ends during its start, and the local reconciler terminates the instance
- **THEN** the gateway SHALL give the start up in the same way

### Requirement: Reports of Failed Starts
`POST /internal/nodes/start-failed` SHALL take a worker's reason for a failed start, if the request carries the cluster token and the join token of a machine whose worker has not joined. The gateway SHALL keep the last reason for each machine, and SHALL go on waiting, because the provider may restart the worker.

#### Scenario: The second attempt works
- **WHEN** a worker reports that its download has broken off, is restarted by the provider, and joins
- **THEN** it SHALL answer the waiting request, and the fleet SHALL no longer show the reason

#### Scenario: A report without the cluster token
- **WHEN** a report arrives with a missing or wrong `x-cluster-token`
- **THEN** the gateway SHALL answer `401` and keep nothing of it

#### Scenario: A report that is too long
- **WHEN** a request with a report has more than 16 KiB
- **THEN** the gateway SHALL answer `413` and keep nothing of it

#### Scenario: A report for a machine that nobody waits for
- **WHEN** the join token of a report belongs to no machine, to one whose worker has joined, or to one that is being deleted
- **THEN** the gateway SHALL answer `404` and keep nothing of it

### Requirement: Clean Reasons for Failed Starts
Before the gateway logs, keeps or shows what a worker reports or what a provider says about a machine, it SHALL treat the text like a provider's message about a refused order. A text with a secret of the order or a key of the provider in it SHALL be left out as a whole, with a note in its place. Any other text SHALL become one line of at most 500 characters.

#### Scenario: A report with a storage key in it
- **WHEN** a worker reports an error message that repeats the storage key of its order
- **THEN** neither the log nor the fleet SHALL contain that key, and the fleet SHALL say that a message was left out

#### Scenario: A report with many lines
- **WHEN** a worker reports 5,000 characters with line breaks and control characters
- **THEN** the fleet SHALL show one line of at most 500 characters from it, without control characters

## MODIFIED Requirements

### Requirement: Fleet State of Cloud Machines
`GET /internal/fleet` SHALL list every cloud machine from its creation until its confirmed deletion with one of the states `starting`, `ready`, `reconnecting` and `deleting`, and SHALL include the last error of a deletion that has failed. For a machine that this run of the gateway has ordered, it SHALL include the `instanceType`. For a machine that is `starting`, it SHALL include as `startError` the worker's last report and what the provider says about the machine, if there is either.

#### Scenario: A deletion keeps failing
- **WHEN** a provider refuses to delete an idle machine
- **THEN** the fleet SHALL list the machine with its provider ID, the state `deleting` and the last error

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second
- **THEN** the fleet SHALL list the machine with the second instance type

#### Scenario: A worker that is being restarted
- **WHEN** a worker has reported that its engine cannot load the model, and the provider restarts it
- **THEN** the fleet SHALL list the machine as `starting`, with that report in `startError`

### Requirement: Explanation of a Failed Start
When no provider has started a worker, the reply SHALL name each provider and each instance type that was tried, with the status or error code of the answer or the kind of failure, and SHALL refer the operator to `ngpu fleet`. This SHALL include a machine that was given up before its worker had joined, and say whether it has ended or the time was over. The reply SHALL NOT contain the provider's own message or the worker's report. The gateway's log SHALL contain both.

#### Scenario: Every GPU in the list is sold out
- **WHEN** a client asks without streaming, and the provider refuses both instance types of the deployment with status `400` and a message
- **THEN** the reply SHALL have status `503` and contain both types and `400 Bad Request`, but not the message
- **AND** the log SHALL contain the message for each type

#### Scenario: The worker has failed on its machine
- **WHEN** a client asks without streaming, the provider refuses the first instance type and starts the second, and that machine ends after its worker has reported an error of the storage
- **THEN** the reply SHALL have status `503`, name both types, and say that the second machine has ended, but SHALL NOT contain the report
- **AND** the log SHALL contain the report

### Requirement: Failed Attempts in the Fleet State
`GET /internal/fleet` SHALL list as `failedAttempts`, for every model, what has not worked at its last start: the provider, the instance type if one was ordered, how long ago it was, and the reason with the provider's message. For a machine, the reason SHALL contain the worker's last report, or else the address at which the gateway expected one. It SHALL list them also when a later attempt of that start has succeeded. The next start of the model SHALL replace them.

#### Scenario: A mistyped instance type
- **WHEN** the first instance type of a deployment is mistyped, and the provider starts the second one
- **THEN** the fleet SHALL list the refused first type next to the running machine

#### Scenario: The next start works at once
- **WHEN** the next start of the model gets its first instance type
- **THEN** the fleet SHALL list no failed attempt of that model

#### Scenario: A model that the engine cannot load
- **WHEN** a worker has reported that its engine cannot load the model, and its machine has ended
- **THEN** the fleet SHALL list the attempt with the provider, the instance type and that report

#### Scenario: A wrong public address
- **WHEN** a machine ends without a report, because its worker could not reach `GATEWAY_PUBLIC_CONTROL_URL`
- **THEN** the reason SHALL say that the worker has reported nothing, and SHALL contain that address
