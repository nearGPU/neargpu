# Spec Delta

## ADDED Requirements

### Requirement: Closed Sign-Up After the First Account
The control plane SHALL create an account without further configuration only while no account exists, and SHALL otherwise refuse to create one with HTTP `403` and the code `SIGN_UP_CLOSED`, on every hosting entrypoint and for every way of creating a user. It SHALL allow further accounts while `ALLOW_SIGN_UP` is `1`, read from the environment or from the Worker bindings, and on a standalone server that seeds the local defaults.

#### Scenario: Signing up on a new control plane
- **WHEN** someone posts to `/api/auth/sign-up/email` and the control plane has no account
- **THEN** the control plane SHALL create the account and return a session token

#### Scenario: A stranger signs up later
- **WHEN** someone posts to `/api/auth/sign-up/email` and the control plane already has an account
- **THEN** the control plane SHALL return HTTP `403` with the code `SIGN_UP_CLOSED`, create nothing, and give the same answer whether or not the email has an account

#### Scenario: A teammate signs up
- **WHEN** the control plane runs with `ALLOW_SIGN_UP=1` and a teammate posts to `/api/auth/sign-up/email`
- **THEN** the control plane SHALL create the account

#### Scenario: Developing locally with seeded defaults
- **WHEN** the standalone server starts without `SEED_LOCAL_DEFAULTS=0` and a developer signs up next to the seeded operator
- **THEN** the control plane SHALL create the account

### Requirement: Organization Membership of Keys and Providers
The control plane SHALL accept an `organizationId` on `POST /api/v1/keys` and `POST /api/v1/providers` only when the authenticated operator is a member of that organization.

#### Scenario: Naming the operator's own organization
- **WHEN** a member of an organization posts its id to `POST /api/v1/keys` and the gateway verifies the issued key via `POST /internal/verify-key`
- **THEN** the control plane SHALL issue the key and return that `organizationId`

#### Scenario: Naming someone else's organization
- **WHEN** an authenticated operator posts the id of an organization that they don't belong to, or one that doesn't exist
- **THEN** the control plane SHALL return HTTP `400` with the same error for both and store nothing
