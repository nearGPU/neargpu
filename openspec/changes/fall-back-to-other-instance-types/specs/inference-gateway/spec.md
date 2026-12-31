# Spec Delta

## ADDED Requirements

### Requirement: Fallback to Other Instance Types
The gateway SHALL order the deployment's `instanceType` from a cloud provider first and, as long as the provider refuses the instance type, each entry of `fallbackInstanceTypes` in turn. It SHALL go on to the next provider when the list is used up, when the provider refuses every order, or when there is no clear answer. Every start SHALL begin at the top of the list again.

#### Scenario: The first GPU is sold out
- **WHEN** a request starts a deployment with two instance types, and the provider refuses the first one with status `400`
- **THEN** the gateway SHALL order the second one with a worker ID and a join token of its own, and that machine SHALL answer the request

#### Scenario: The credit is used up
- **WHEN** a provider refuses the first of three instance types with status `402`
- **THEN** the gateway SHALL NOT order the other two there, and SHALL go on to the next provider

#### Scenario: The provider gives no clear answer
- **WHEN** a provider does not answer the order for the first instance type
- **THEN** the gateway SHALL NOT order another type there, because there may already be a machine, and SHALL go on to the next provider

#### Scenario: Two clouds with names of their own
- **WHEN** a deployment has RunPod and EC2 as its providers and the instance types `NVIDIA RTX A5000` and `g6.xlarge`, and RunPod refuses both
- **THEN** the gateway SHALL order both types from EC2 in turn, until EC2 accepts `g6.xlarge`

#### Scenario: The machine is not needed any more
- **WHEN** a worker joins while the gateway goes through the instance types, and the deployment needs no other one
- **THEN** the gateway SHALL NOT order another type

### Requirement: Explanation of a Failed Start
When no provider has started a worker, the reply SHALL name each provider and each instance type that was tried, with the status or error code of the answer or the kind of failure, and SHALL refer the operator to `ngpu fleet`. It SHALL NOT contain the provider's own message. The gateway's log SHALL contain that message.

#### Scenario: Every GPU in the list is sold out
- **WHEN** a client asks without streaming, and the provider refuses both instance types of the deployment with status `400` and a message
- **THEN** the reply SHALL have status `503` and contain both types and `400 Bad Request`, but not the message
- **AND** the log SHALL contain the message for each type

### Requirement: Failed Attempts in the Fleet State
`GET /internal/fleet` SHALL list as `failedAttempts`, for every model, the attempts of its last start that have led to no worker and no machine: the provider, the instance type if one was ordered, how long ago it was, and the reason with the provider's message. It SHALL list them also when a later attempt of that start has succeeded. The next start of the model SHALL replace them.

#### Scenario: A mistyped instance type
- **WHEN** the first instance type of a deployment is mistyped, and the provider starts the second one
- **THEN** the fleet SHALL list the refused first type next to the running machine

#### Scenario: The next start works at once
- **WHEN** the next start of the model gets its first instance type
- **THEN** the fleet SHALL list no failed attempt of that model

## MODIFIED Requirements

### Requirement: Fleet State of Cloud Machines
`GET /internal/fleet` SHALL list every cloud machine from its creation until its confirmed deletion with one of the states `starting`, `ready`, `reconnecting` and `deleting`, and SHALL include the last error of a deletion that has failed. For a machine that this run of the gateway has ordered, it SHALL include the `instanceType`.

#### Scenario: A deletion keeps failing
- **WHEN** a provider refuses to delete an idle machine
- **THEN** the fleet SHALL list the machine with its provider ID, the state `deleting` and the last error

#### Scenario: Seeing which GPU is running
- **WHEN** the provider has refused the first instance type of a deployment and started the second
- **THEN** the fleet SHALL list the machine with the second instance type
