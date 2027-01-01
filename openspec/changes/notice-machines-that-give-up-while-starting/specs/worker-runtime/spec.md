# Spec Delta

## ADDED Requirements

### Requirement: Rented Workers Report a Failed Start
When a worker on a rented machine cannot fetch its model or start its engine, it SHALL send the reason to the gateway before it exits, in at most 2,000 characters, and SHALL wait for the answer at most 10 seconds. It SHALL then exit with a status other than `0`, whatever the answer was, so that the provider can restart it.

#### Scenario: The storage refuses the key
- **WHEN** the storage answers the download of the model with `AccessDenied`
- **THEN** the worker SHALL report an error that contains `AccessDenied`, and exit with a status other than `0`

#### Scenario: An older gateway
- **WHEN** the gateway does not know such reports and answers with status `404`
- **THEN** the worker SHALL exit with the same status as after a report that was taken

#### Scenario: The gateway does not answer
- **WHEN** the gateway cannot be reached, or takes the connection and stays silent
- **THEN** the worker SHALL exit at most 10 seconds later, with the same status

### Requirement: Explanation of a Refusal by the Storage
When the storage refuses a download or an upload, the worker's error SHALL name the file that was asked for, and the status, the error code and the message of the storage's answer. It SHALL contain nothing else from that answer, and no message that repeats one of the worker's keys, because the errors of a standby node reach clients.

#### Scenario: The storage does not know the key
- **WHEN** Amazon S3 refuses a download with status `403`, the code `InvalidAccessKeyId`, a message and the ID of the key
- **THEN** the error SHALL contain the status, the code and the message, but not the ID

#### Scenario: The storage names the key in its message
- **WHEN** a storage refuses a download with the message `The key 'AKIA…' is not valid`, which holds the ID of the worker's key
- **THEN** the error SHALL contain the status and the code, and a note in place of the message

#### Scenario: A web page in place of the storage
- **WHEN** the address of the storage answers with status `403` and a web page of 20,000 characters
- **THEN** the error SHALL contain the status, and nothing of the page

#### Scenario: A file that is not a manifest
- **WHEN** the address of the storage answers every request with status `200` and a web page
- **THEN** the error SHALL say that the file is not the manifest of a model, and contain nothing of the page

#### Scenario: Nobody answers at the address
- **WHEN** no connection to the storage can be opened
- **THEN** the error SHALL say why, such as `Connection refused`

### Requirement: Rented Workers Quote `llama-server`
When `llama-server` exits during its start on a rented machine, the worker SHALL report its exit status and the lines in which it names the cause. These are not the last ones: after the cause, `llama-server` writes what follows from it. Every line SHALL still appear in the worker's own log. In what reaches clients, the worker SHALL NOT quote `llama-server`, because its lines can contain paths or parts of a request.

#### Scenario: A model file that was cut off
- **WHEN** `llama-server` cannot load a model file because its end is missing
- **THEN** the report SHALL contain `model is corrupted or incomplete`, and not only the last line, `exiting due to model loading error`

#### Scenario: A file that is no model
- **WHEN** `llama-server` marks `invalid magic characters` as an error, and then only writes that it has failed to load the model
- **THEN** the report SHALL contain `invalid magic characters`

#### Scenario: Too little memory
- **WHEN** `llama-server` exits because it cannot allocate memory for the model
- **THEN** the report SHALL contain the line that says so

#### Scenario: A mistyped engine flag
- **WHEN** `llama-server` exits with the single line `error: invalid argument: --no-such-flag`
- **THEN** the report SHALL contain that line

#### Scenario: The same failure on a standby Mac
- **WHEN** `llama-server` exits for the same reason on a standby node
- **THEN** the error SHALL name only the exit status, as before
