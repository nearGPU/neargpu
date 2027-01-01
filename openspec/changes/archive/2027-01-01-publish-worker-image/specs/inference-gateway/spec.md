# Spec Delta

## ADDED Requirements

### Requirement: Default Worker Image
While `WORKER_CONTAINER_IMAGE` is unset or blank, the gateway SHALL start cloud machines with the published worker image of its own version, `ghcr.io/neargpu/worker-cuda:<version>`.

#### Scenario: A gateway without an image setting
- **WHEN** a gateway of version `0.3.0` starts a cloud machine while `WORKER_CONTAINER_IMAGE` is unset
- **THEN** it SHALL ask the provider for `ghcr.io/neargpu/worker-cuda:0.3.0`

#### Scenario: An operator's own image
- **WHEN** a gateway starts a cloud machine while `WORKER_CONTAINER_IMAGE` names an image
- **THEN** it SHALL ask the provider for exactly that image
