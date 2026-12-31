# Spec Delta

## ADDED Requirements

### Requirement: Fallback Instance Types of a Deployment
`POST /api/v1/deployments` SHALL accept `fallbackInstanceTypes`, an ordered list of up to 32 instance types to try after `instanceType`. Without it, the list SHALL be empty. The control plane SHALL return the list with the deployment on `GET /api/v1/deployments` and `GET /internal/deployments/:modelId`.

#### Scenario: Creating a deployment with several instance types
- **WHEN** an authenticated operator posts a deployment with `instanceType: "NVIDIA RTX A5000"` and `fallbackInstanceTypes: ["NVIDIA GeForce RTX 4090", "g6.xlarge"]`
- **THEN** `GET /internal/deployments/:modelId` SHALL return both fields, with the names in the same order

#### Scenario: A deployment from before the update
- **WHEN** the control plane starts on a database whose deployments have no such list
- **THEN** it SHALL return them with their `instanceType` and an empty `fallbackInstanceTypes`

#### Scenario: A list that is too long
- **WHEN** a deployment is posted with 33 names in `fallbackInstanceTypes`, or with an empty name
- **THEN** the control plane SHALL answer with status `400` and SHALL NOT create the deployment
