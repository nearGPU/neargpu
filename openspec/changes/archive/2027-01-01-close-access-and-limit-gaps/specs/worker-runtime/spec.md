# Spec Delta

## ADDED Requirements

### Requirement: Cluster Token Stays With the Gateway
The worker node agent and the local reconciler SHALL follow a redirect of the gateway only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the error SHALL name that server.

#### Scenario: A shard is fetched from an address that has moved
- **WHEN** a worker fetches an overflow shard, and the gateway's address answers with a redirect to another server
- **THEN** that server SHALL NOT get the cluster token, and the start SHALL fail with an error that names it

#### Scenario: A worker registers at an address without encryption
- **WHEN** a worker registers at an address with `http://`, and the server redirects to the same host with `https://`
- **THEN** the join token and the cluster token SHALL NOT be sent a second time, and the error SHALL name the address with `https://`
