## ADDED Requirements

### Requirement: Failed Queries in the Log
When a database query fails, the control plane SHALL log the statement with its placeholders and the reason that the database gave. Whichever library writes the line, it SHALL hold neither the values that the statement was sent with nor the row that the database repeats when it refuses one.

#### Scenario: The database can't be reached
- **WHEN** an operator signs in, or sends a request with a session, while the database can't be reached
- **THEN** the control plane SHALL return HTTP `500`, and its log SHALL hold the statement and the reason, but no session token, email or password

#### Scenario: The database refuses a row
- **WHEN** a unique constraint refuses an insert, on the hosted database or on the local one
- **THEN** the logged error SHALL name the code and the constraint, but not the value that is taken
