# Spec Delta

## ADDED Requirements

### Requirement: Names of Models and Providers Are Taken Literally
The gateway SHALL ask the control plane for exactly the model and the provider that a request names, whatever characters the names contain. When the answer is about another model or another provider, the gateway SHALL treat the requested one as unknown and SHALL start no worker for it.

#### Scenario: Other spellings of a deployed model
- **WHEN** `qwen` is deployed at a cloud provider with `maxReplicas: 1`, and a client with a key for all models asks for `qwen?1`, `qwen#1`, `x/../qwen` and `qwen` with a line break in it
- **THEN** the gateway SHALL answer each request as for an unknown model, and SHALL order no machine

#### Scenario: An invisible character after the provider's name
- **WHEN** a client with a key for `qwen` alone asks for `qwen@runpod-prod` followed by the character U+FEFF
- **THEN** the gateway SHALL answer as for an unknown provider, and SHALL order no machine

#### Scenario: A provider's name in the header that is not plain ASCII
- **WHEN** a request names the provider `büro-mac` in `x-ngpu-provider`
- **THEN** the gateway SHALL ask for that provider and SHALL NOT use the default one instead, and SHALL answer with status `400` when the header is not valid UTF-8

#### Scenario: A name that looks like a path
- **WHEN** a client asks for the model `../../api/v1/usage`
- **THEN** the gateway SHALL ask the control plane for nothing else than a deployment of that name

#### Scenario: A model with a slash in its name
- **WHEN** the model `Qwen/Qwen3-4B` is deployed, and an authorized client asks for it
- **THEN** the gateway SHALL start the deployment's worker, and that worker SHALL answer the request

### Requirement: No Memory of Unknown Names
The gateway SHALL keep nothing in its memory about a model or a provider that it could not look up, once the requests for it have been answered.

#### Scenario: Many names that do not exist
- **WHEN** a client with a key for `qwen` alone asks for `qwen` at 1,000 different providers that don't exist
- **THEN** the gateway SHALL hold no entry for any of them afterwards, and the worker of `qwen` SHALL go on answering

### Requirement: Gateway Secrets Stay With Their Server
The gateway SHALL follow a redirect only when scheme, host and port stay the same. Any other redirect SHALL fail the call without a request to the other server, and the gateway's log SHALL name that server. This SHALL hold for calls to the control plane, which carry the internal secret, and for requests that the gateway passes on to an engine.

#### Scenario: The control plane's address leads to another server
- **WHEN** the check of an API key is answered with a redirect to another server
- **THEN** the gateway SHALL send that server nothing, SHALL answer the client with status `502`, and SHALL name the server in its log

#### Scenario: An address without encryption
- **WHEN** `CONTROL_PLANE_URL` begins with `http://`, and the server there redirects every request to the same host with `https://`
- **THEN** the calls SHALL fail, and the log SHALL name the address with `https://`

### Requirement: Time Limit for Control Plane Calls
Every call of the gateway to the control plane SHALL fail when no complete answer has arrived after 30 seconds. Calls with a shorter limit SHALL keep it.

#### Scenario: The control plane accepts the connection and stays silent
- **WHEN** a client uses a key that the gateway has not checked yet, and the control plane never answers
- **THEN** the client SHALL get status `502` after 30 seconds

### Requirement: Reading the Catalog for GET /v1/models
For `GET /v1/models`, the gateway SHALL read the models and the deployments from the control plane with its internal secret. When it cannot read one of the two lists, it SHALL answer with status `502` and write the reason to its log. It SHALL NOT answer with an empty or a shorter list instead.

#### Scenario: The catalog needs a login
- **WHEN** the control plane refuses to list its models without a login, and an authorized client calls `GET /v1/models`
- **THEN** the gateway SHALL answer with the models and the provider-qualified names that the key may use

#### Scenario: The control plane refuses the gateway
- **WHEN** the control plane answers one of the two lists with status `401`
- **THEN** the client SHALL get status `502`, and the log SHALL name the list and the status
