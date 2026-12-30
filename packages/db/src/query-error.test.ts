import { afterEach, expect, test } from "bun:test";
import { neonConfig } from "@neondatabase/serverless";
import { bootstrapSchema, createDatabase, eq, session, user } from "./index.ts";

// drizzle-orm 0.45 puts the values of a failed query into its error, and from there
// they get into the log. `patches/` leaves them out, as drizzle-orm 1.0 does by
// itself. An update of drizzle-orm drops the patch without a word: these tests don't.

const TOKEN = "session-token-of-an-operator";
const EMAIL = "operator@example.com";

const cleanups: Array<() => unknown> = [];
afterEach(async () => {
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

/** The hosted database, with a server on this machine in its place. */
function hostedDatabase(answer: () => Response) {
  const server = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: answer });
  const { fetchEndpoint } = neonConfig;
  neonConfig.fetchEndpoint = `${server.url}sql`;
  cleanups.push(() => {
    neonConfig.fetchEndpoint = fetchEndpoint;
    return server.stop(true);
  });
  const { db } = createDatabase({ databaseUrl: "postgresql://user:password@db.example.com/db" });
  return { db, server };
}

/** What a log shows of the error that a query ends with. */
async function logged(query: PromiseLike<unknown>) {
  const error = await Promise.resolve(query).then(
    () => undefined,
    (reason: unknown) => reason,
  );
  expect(error).toBeInstanceOf(Error);
  return Bun.inspect(error);
}

const addOperator = (db: ReturnType<typeof createDatabase>["db"]) =>
  db.insert(user).values({ id: crypto.randomUUID(), name: "Operator", email: EMAIL });

test("an unreachable database leaves the query in the log, but no value", async () => {
  const { db, server } = hostedDatabase(() => new Response());
  await server.stop(true);

  const line = await logged(db.select().from(session).where(eq(session.token, TOKEN)));
  expect(line).toContain('from "session" where "session"."token" = $1');
  expect(line).not.toContain(TOKEN);
});

test("a row that the hosted database refuses leaves the reason in the log, but no value", async () => {
  const { db } = hostedDatabase(() =>
    Response.json(
      {
        message: 'duplicate key value violates unique constraint "user_email_unique"',
        severity: "ERROR",
        code: "23505",
        detail: `Key (email)=(${EMAIL}) already exists.`,
        where: `unnamed portal with parameters: $1 = 'Operator', $2 = '${EMAIL}'`,
        constraint: "user_email_unique",
      },
      { status: 400 },
    ),
  );

  const line = await logged(addOperator(db));
  expect(line).toContain('insert into "user"');
  expect(line).toContain("23505");
  expect(line).toContain("user_email_unique");
  expect(line).not.toContain(EMAIL);
});

test("a row that the local database refuses leaves the reason in the log, but no value", async () => {
  const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
  cleanups.push(close);
  await bootstrapSchema(db, pglite);
  await addOperator(db);

  const line = await logged(addOperator(db));
  expect(line).toContain("23505");
  expect(line).not.toContain(EMAIL);
});
