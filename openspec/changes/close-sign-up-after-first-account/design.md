# Design

## Context

See `proposal.md` for the motivation and the delta specs for the behavior. `createAuth` (`apps/control-plane/src/auth.ts`) turns on email and password sign-up without any condition, and the routes in `src/app.ts` ask only whether there is a session, not whose. Three entrypoints build it: `server.ts` (Bun), `index.ts` (Vercel) and `worker.ts` (Cloudflare Workers, which reads only its `env` bindings).

## Goals / Non-Goals

**Goals:**

- A stranger who can reach the Control Plane can't become an operator.
- A new deployment works as before: deploy, then `ngpu login --sign-up`.
- Local development, `bun run e2e:offline` and local benchmark runs work as before.

**Non-Goals:**

- Roles, invitations by email, and access to the catalog lists.

## Decisions

### 1. Only the first account can be created

- **Decision**: Sign-up is open while the `user` table is empty, and closed afterwards. `ALLOW_SIGN_UP=1` opens it.
- **Alternatives considered**:
  - A flag that closes sign-up, open by default. Rejected: whoever doesn't read about the flag stays exposed.
  - A list of allowed emails. Rejected: nothing here can check that an email belongs to the person who types it.
  - Roles and invitations. A larger feature that this fix doesn't need.

### 2. Checked before the endpoint and before the insert

- **Decision**: One function runs in two hooks. A request hook on `/sign-up/email` refuses before the endpoint looks the email up; otherwise an email that has an account would get a different answer, and a stranger could test emails. A database hook before a user is created covers every other way of creating one, so that a sign-in method added later can't bypass the rule.

### 3. A seeded server stays open

- **Decision**: `server.ts` passes `allowSignUp` while it seeds the local defaults. The seeded operator's password is in the source, so closing sign-up would protect nothing, and the quickstart signs up a second account next to the seeded one. Turning seeding off, as the guides ask before a server goes on a network, closes sign-up as well.

### 4. Organizations by membership

- **Decision**: Look the pair of user and organization up in `member` when a key or provider is created. Someone else's organization and one that doesn't exist get the same `400`, so the answer doesn't tell which ids exist.

### 5. The benchmark runner keeps its own account where it can

- **Decision**: On a seeded server a run signs up as before, now with a random password: nothing uses it again. On a closed Control Plane the runner stops and names `ngpu keys create` with `--api-key` and `--api-key-id`, which exist already.
- **Alternatives considered**: Reading the operator's session from the CLI's configuration file. Rejected: it ties two packages together to save one command.

## Risks / Trade-offs

- **[Risk] A stranger signs up before the owner does** → **Mitigation**: The owner's own sign-up is then refused, so they notice. The guide asks to sign up right after deploying and says what to do when sign-up is already closed: start again with an empty database.
- **[Risk] Two sign-ups in the same instant on an empty database both pass** → **Mitigation**: The Neon HTTP driver has no transaction to hold them apart. The guide asks to look at the `user` table once.
- **[Risk] Accounts from before this change stay operators** → **Mitigation**: The guide says to look for unknown accounts and for old `bench-…@local.inference` ones after updating, and that deleting a user deletes their sessions and keys.
- **[Risk] `ALLOW_SIGN_UP=1` is left on** → **Mitigation**: The reference and the guide say to remove it when the teammate has signed up.

## Migration Plan

1. Deploy the Control Plane. An existing database has accounts, so sign-up is closed from the first request.
2. Look at the `user` table as described above.

There is no schema change. Going back to the previous version opens sign-up again.
