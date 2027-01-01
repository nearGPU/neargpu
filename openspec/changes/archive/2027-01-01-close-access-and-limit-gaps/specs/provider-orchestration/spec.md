# Spec Delta

## ADDED Requirements

### Requirement: Provider Keys Stay With Their Provider
A driver SHALL follow a redirect of a provider's API only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the error SHALL name that server. A create call that fails this way SHALL count as one without a clear answer, and a deletion SHALL NOT count as confirmed.

#### Scenario: An order is sent on to another server
- **WHEN** a provider answers an order with status `302` or `307` and the address of another server
- **THEN** that server SHALL get no request, and so neither the provider's key nor the order with its storage keys
- **AND** the driver SHALL report that there is no clear answer, and name the other server

#### Scenario: A deletion is sent on to another server
- **WHEN** a provider answers the deletion of a machine with a redirect to another server
- **THEN** `terminate` SHALL report a failure, so that the gateway tries again

#### Scenario: A redirect within the provider's API
- **WHEN** a provider redirects `DELETE /pods/pod-1` to `/pods/pod-1/` on the same server
- **THEN** the driver SHALL follow it and delete the machine
