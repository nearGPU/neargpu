import { afterEach, expect, spyOn, test } from "bun:test";
import { bootstrapSchema, createDatabase } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";

const BASE_URL = "http://localhost:3001";
const OPERATOR = { email: "operator@example.com", password: "strong-offline-password-123!" };

const cleanups: Array<() => unknown> = [];
afterEach(async () => {
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

/** Collects what the Control Plane and its libraries write to the console, as it is printed. */
function readLog() {
  const lines: string[] = [];
  for (const method of ["error", "warn", "log", "info"] as const) {
    const spy = spyOn(console, method).mockImplementation((...line: unknown[]) => {
      lines.push(line.map((it) => (typeof it === "string" ? it : Bun.inspect(it))).join(" "));
    });
    cleanups.push(() => spy.mockRestore());
  }
  return lines;
}

test("a database that goes away leaves no session, email or password in the log", async () => {
  const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
  cleanups.push(close);
  await bootstrapSchema(db, pglite);
  const secret = "test-secret-with-at-least-32-characters-long!!";
  const app = createControlPlaneApp({
    db,
    auth: createAuth(db, { baseURL: BASE_URL, secret }),
    internalSharedSecret: "test-gateway-secret",
    credentialsEncryptionSecret: "test-credentials-key",
  });
  const send = (path: string, headers: Record<string, string>, body?: object) =>
    app.fetch(
      new Request(`${BASE_URL}${path}`, {
        method: body ? "POST" : "GET",
        headers: { "Content-Type": "application/json", ...headers },
        body: body && JSON.stringify(body),
      }),
    );

  const signedUp = await send("/api/auth/sign-up/email", {}, { name: "Operator", ...OPERATOR });
  const { token } = (await signedUp.json()) as { token: string };
  const session = { Authorization: `Bearer ${token}` };
  expect((await send("/api/v1/keys", session)).status).toBe(200);

  const query = spyOn(pglite!, "query").mockRejectedValue(new Error("connection refused"));
  cleanups.push(() => query.mockRestore());

  for (const [path, headers, body] of [
    ["/api/v1/keys", session],
    ["/api/auth/get-session", session],
    ["/api/auth/sign-in/email", {}, OPERATOR],
  ] as const) {
    const lines = readLog();
    expect((await send(path, headers, body)).status).toBe(500);

    const log = lines.join("\n");
    expect(log).toContain("Failed query: select");
    expect(log).toContain("connection refused");
    for (const value of [token, OPERATOR.email, OPERATOR.password]) {
      expect(log).not.toContain(value);
    }
  }
});
