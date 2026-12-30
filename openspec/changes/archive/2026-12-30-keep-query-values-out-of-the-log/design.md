# Design

## Context

See `proposal.md` for the motivation and the delta spec for the behavior. A failed query reaches the log in three ways: through Hono's error handler, through Better Auth's logger, and through its router, which prints an error without asking that logger.

## Goals / Non-Goals

**Goals:**

- No line holds the values of a failed query, whoever writes it.
- The log still says which statement failed and why.

**Non-Goals:**

- A general filter for the log.

## Decisions

### 1. Leave the values out of the error

- **Decision**: A patch of drizzle-orm 0.45.2 builds its error without the values. drizzle-orm 1.0 does the same unless `paramsInErrors` is set, so the patch goes when 1.0 comes.
- **Alternatives considered**:
  - A log function for Better Auth and an error handler for Hono. Rejected: the router prints past both.
  - A filter in front of the console. Rejected: it would have to recognize values in any text.
  - drizzle-orm 1.0 now. Rejected: it is a release candidate and changes much more.

### 2. Hide what the database repeats

- **Decision**: The same patch marks `detail` and `where`, and the `params` of PGlite, as not enumerable. Code that reads them by name still can, and no console prints them.

### 3. Tests notice when the patch is gone

- **Decision**: Bun applies a patch to one exact version, so an update of drizzle-orm drops it without a word. The tests run a failing query through the hosted driver and the local one, and look for the values in what is printed.

## Risks / Trade-offs

- **[Risk] Finding the cause of a failed query gets harder without its values** → **Mitigation**: The statement, the code and the constraint stay, and drizzle-orm's `logger` option shows the values while developing.
