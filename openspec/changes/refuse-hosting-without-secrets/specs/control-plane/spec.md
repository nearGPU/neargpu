# Spec Delta

## ADDED Requirements

### Requirement: Secrets of a Hosted Control Plane
On Vercel, on Cloudflare Workers and on a standalone server that doesn't seed the local defaults, the control plane SHALL serve no request while `BETTER_AUTH_SECRET` or `INTERNAL_CONTROL_SECRET` is unset, blank or a value from the source code, or while `PROVIDER_CREDENTIALS_KEY` is set to such a value. It SHALL name every variable that is missing and show no secret.

#### Scenario: A serverless deployment without the shared secret
- **WHEN** the control plane runs on Vercel or Cloudflare Workers without an `INTERNAL_CONTROL_SECRET` of its own and a request arrives at any route
- **THEN** the control plane SHALL return HTTP `500` with an error that names `INTERNAL_CONTROL_SECRET`, whatever `x-internal-secret` header the request carries

#### Scenario: A standalone server without secrets
- **WHEN** the standalone server starts with `SEED_LOCAL_DEFAULTS=0` and without `BETTER_AUTH_SECRET` and `INTERNAL_CONTROL_SECRET`
- **THEN** it SHALL exit with an error that names both before it listens or opens the database

#### Scenario: A hosted control plane with its own secrets
- **WHEN** both secrets are set, `PROVIDER_CREDENTIALS_KEY` is not, and a request to `/internal/verify-key` carries the default from the source, an empty secret or none
- **THEN** the control plane SHALL return HTTP `403`, and SHALL encrypt provider credentials with `BETTER_AUTH_SECRET`

#### Scenario: Developing locally without secrets
- **WHEN** the standalone server starts without `SEED_LOCAL_DEFAULTS=0` and without any secret
- **THEN** it SHALL start and accept the default that the gateway sends
