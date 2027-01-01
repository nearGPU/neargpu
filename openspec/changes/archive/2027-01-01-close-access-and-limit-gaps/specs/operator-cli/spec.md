# Spec Delta

## ADDED Requirements

### Requirement: Login for Every Catalog Command
`ngpu` SHALL send the operator's login with every call to a route under `/api/v1`, lists included. Without a login, it SHALL stop before the call with an error that names `ngpu login`. When the control plane refuses the login with HTTP `401`, `ngpu` SHALL say that the login has ended or is not valid there, and name `ngpu login`.

#### Scenario: Listing the models
- **WHEN** an operator has logged in and runs `ngpu models list`
- **THEN** the request SHALL carry the stored login as its bearer token

#### Scenario: No login yet
- **WHEN** someone runs `ngpu usage` without a login
- **THEN** the CLI SHALL exit non-zero, name `ngpu login`, and send nothing

#### Scenario: The login has ended
- **WHEN** an operator runs `ngpu deployments list` with a login that has run out
- **THEN** the CLI SHALL exit non-zero and tell the operator to run `ngpu login` again

### Requirement: Stored Secrets Go to Their Own Server
`ngpu` SHALL send the login in its configuration file only to the control plane whose address the file holds, and the cluster token in the file only to the gateway whose address the file holds. For another address, it SHALL act as if there were none, and say which address the stored one belongs to. A login or cluster token from a flag or an environment variable SHALL go to the address in use.

#### Scenario: The lists of another control plane
- **WHEN** an operator is logged in to `https://cp.example.com` and runs `ngpu models list --control-plane-url https://demo.example.org`
- **THEN** the CLI SHALL send nothing, and SHALL say that the stored login belongs to `https://cp.example.com`

#### Scenario: The fleet of another gateway
- **WHEN** the file holds a cluster token for `https://gw.example.com` and the operator runs `ngpu fleet --gateway-url https://demo.example.org`
- **THEN** the request SHALL NOT carry the token, and the CLI SHALL say where the stored one belongs

#### Scenario: A login from the command line
- **WHEN** an operator runs `ngpu models list --control-plane-url https://demo.example.org --token <login>`
- **THEN** the CLI SHALL send that login to `https://demo.example.org`

#### Scenario: Logging in with another gateway
- **WHEN** the file holds a cluster token for `https://gw.example.com`, and the operator runs `ngpu login` with `--gateway-url https://demo.example.org` and without `--cluster-token`
- **THEN** the file SHALL hold the new address without a cluster token

### Requirement: No Redirects in the CLI
`ngpu` SHALL NOT follow a redirect. It SHALL fail with an error that names the server to which the answer leads, because the next request could hand a login, a password, a provider's key or the cluster token to that server.

#### Scenario: Logging in at an address that has moved
- **WHEN** an operator runs `ngpu login`, and the address answers with status `307` and the address of another server
- **THEN** the password SHALL NOT be sent there, and the error SHALL name that server

#### Scenario: An address without encryption
- **WHEN** an operator passes `--control-plane-url http://cp.example.com`, and the server redirects to `https://cp.example.com`
- **THEN** the CLI SHALL exit non-zero, and the error SHALL name `https://cp.example.com`

### Requirement: Refusing What the CLI Does Not Understand
Before it sends or starts anything, `ngpu` SHALL refuse a flag that the command does not have, a flag without a value or with an empty one, a value for a flag that takes none, text where a number belongs, a fraction or a negative number where only a whole number fits, and words too many. The error SHALL name the flag or the word and, for an unknown flag, list the flags of the command. Values that begin with a dash SHALL stay possible.

#### Scenario: A mistyped flag
- **WHEN** an operator runs `ngpu keys create --name teammate --modles qwen`
- **THEN** no key SHALL be created, and the error SHALL name `--modles` and list `--models` among the flags of the command

#### Scenario: A flag of another command
- **WHEN** an operator runs `ngpu keys create --name teammate --model qwen`
- **THEN** no key SHALL be created, and the error SHALL name `--model`

#### Scenario: An empty value
- **WHEN** an operator runs `ngpu keys create` with `--models ""`, with `--models ,` or with `--models` as its last word
- **THEN** no key SHALL be created, and the error SHALL name `--models`

#### Scenario: A number with a unit
- **WHEN** an operator runs `ngpu deployments create` with `--idle-timeout 10m`
- **THEN** no deployment SHALL be created, and the error SHALL name `--idle-timeout` and `10m`

#### Scenario: Two keys at once
- **WHEN** an operator runs `ngpu keys revoke key-1 key-2`
- **THEN** the CLI SHALL revoke neither, and the error SHALL name `key-2`

#### Scenario: Flags for the engine
- **WHEN** an operator runs `ngpu models update qwen --extra-arg --reasoning-effort --extra-arg low`
- **THEN** the CLI SHALL store both words as arguments of the engine

### Requirement: Stored Text in the Terminal
Except with `--json`, `ngpu` SHALL show every character that a terminal obeys instead of printing as text, such as `U+001B`, wherever it prints something that others have stored or sent: names, addresses, engine settings, errors and answers. The tabs between the columns of a list SHALL stay.

#### Scenario: A provider's name with control characters
- **WHEN** the name of a provider contains the character that begins a terminal command, and an operator runs `ngpu providers list`
- **THEN** the output SHALL contain the text `U+001B` in its place, and one line for that provider

#### Scenario: An error with control characters
- **WHEN** the control plane refuses a request with a message that contains U+009B or U+202E
- **THEN** the CLI SHALL print `U+009B` or `U+202E` in its place

#### Scenario: A program reads the list
- **WHEN** the same list is read with `--json`
- **THEN** the output SHALL be valid JSON with the stored name, and nothing in it SHALL be replaced
