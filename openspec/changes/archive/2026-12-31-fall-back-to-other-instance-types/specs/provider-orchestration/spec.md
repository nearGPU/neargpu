# Spec Delta

## ADDED Requirements

### Requirement: Kinds of Failed Create Calls
When a create call fails, the driver SHALL report which of three cases it is: the provider refuses the instance type, the provider refuses every order for now (HTTP status `401`, `402` or `429`), or there is no clear answer. Any other status from `400` to `499`, and `InsufficientInstanceCapacity` on EC2, SHALL count as a refusal of the instance type.

#### Scenario: RunPod has no such GPU left
- **WHEN** RunPod answers a create call with status `400`
- **THEN** the driver SHALL report that the provider refuses the instance type

#### Scenario: EC2 has no capacity for the type
- **WHEN** EC2 answers a create call with the code `InsufficientInstanceCapacity` and status `500`
- **THEN** the driver SHALL report that the provider refuses the instance type, although the status is that of a server error

#### Scenario: The credit is used up
- **WHEN** a provider answers a create call with status `402`
- **THEN** the driver SHALL report that the provider refuses every order for now

#### Scenario: The provider has an outage
- **WHEN** every attempt of a create call ends with a timeout or with status `502`
- **THEN** the driver SHALL report that there is no clear answer

### Requirement: Reasons of Refused Create Calls
When a provider refuses a create call, the driver SHALL report the status, or on EC2 the error code, and the message in which the provider explains the refusal, on one line and cut to 500 characters. If it finds no such message, it SHALL report the status alone.

#### Scenario: RunPod explains a refusal
- **WHEN** RunPod answers with status `400` and `{"title": "Bad Request", "status": 400, "detail": "no capacity"}`
- **THEN** the driver SHALL report the status `400` and the message `no capacity`

#### Scenario: A page instead of a message
- **WHEN** a provider answers with status `403` and a page of HTML
- **THEN** the driver SHALL report the status `403` alone

#### Scenario: A message with line breaks
- **WHEN** a provider's message contains line breaks or other control characters
- **THEN** the driver SHALL report it without them, so that it cannot look like several lines of the log

#### Scenario: An answer that does not end
- **WHEN** RunPod answers with status `400` and goes on sending text
- **THEN** the driver SHALL stop reading after 64 KiB and report the status alone

### Requirement: No Secrets in Reasons
A reported message SHALL NOT contain a storage key, the join token, the cluster token or a key of the provider, nor 12 or more characters in a row of one. The driver SHALL leave such a message out as a whole and say so in its place. Any run of more than 100 characters without a space SHALL be left out of a message, because it can be the encoded order.

#### Scenario: The provider repeats the order
- **WHEN** a provider refuses an order, and its message quotes the worker's settings with a storage key in them
- **THEN** the driver SHALL report the status, and that it has left the message out because it repeats a secret

#### Scenario: The provider repeats a part of a secret
- **WHEN** the message quotes the worker's settings and breaks off after the first 20 characters of the cluster token
- **THEN** the driver SHALL leave the message out in the same way

#### Scenario: The provider repeats the encoded order
- **WHEN** OpenStack's message quotes the value of `user_data`, which is the order in Base64
- **THEN** the reported message SHALL NOT contain that value
