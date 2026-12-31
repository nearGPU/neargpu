import { afterEach, describe, expect, test } from "bun:test";
import { bootstrapSchema, createDatabase, session } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import { seedDefaultLocalCatalog } from "./server.ts";

const BASE_URL = "http://localhost:3001";
const INTERNAL_SECRET = { "x-internal-secret": "test-gateway-secret" };

const cleanups: Array<() => unknown> = [];
afterEach(async () => {
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

/** A Control Plane with the local catalog, one signed-up operator and one API key of theirs. */
async function startControlPlane() {
  const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
  cleanups.push(close);
  await bootstrapSchema(db, pglite);
  const auth = createAuth(db, {
    baseURL: BASE_URL,
    secret: "test-secret-with-at-least-32-characters-long!!",
    allowSignUp: true,
  });
  await seedDefaultLocalCatalog(db, auth);
  const createApp = () =>
    createControlPlaneApp({
      db,
      auth,
      internalSharedSecret: "test-gateway-secret",
      credentialsEncryptionSecret: "test-credentials-key",
    });

  const json = { "Content-Type": "application/json" };
  const signUp = await createApp().request(`${BASE_URL}/api/auth/sign-up/email`, {
    method: "POST",
    headers: json,
    body: JSON.stringify({ name: "Someone", email: "a@example.com", password: "long-password-1!" }),
  });
  const login = { Authorization: `Bearer ${signUp.headers.get("set-auth-token")}` };
  const newKey = await createApp().request(`${BASE_URL}/api/v1/keys`, {
    method: "POST",
    headers: { ...json, ...login },
    body: JSON.stringify({ name: "harness" }),
  });
  expect(newKey.status).toBe(201);
  const { rawKey } = (await newKey.json()) as { rawKey: string };
  expect(rawKey).toStartWith("ngpu_sk_");

  // One that has answered nothing yet, because a route can't be added later than that
  const app = createApp();
  const send = (request: string, headers: Record<string, string> = {}) => {
    const [method, path] = request.split(" ");
    return app.request(`${BASE_URL}${path}`, { method, headers });
  };
  const routesUnder = (start: string) =>
    app.routes
      .filter(({ method, path }) => method !== "ALL" && path.startsWith(start))
      .map(({ method, path }) => `${method} ${path.replace(/:\w+/, "some-id")}`);
  return { db, app, login, apiKey: { Authorization: `Bearer ${rawKey}` }, send, routesUnder };
}

describe("Login for the catalog", () => {
  test("every request under /api/v1 needs a login, and two lists take the internal secret instead", async () => {
    const { apiKey, send, routesUnder } = await startControlPlane();
    const requests = [
      ...routesUnder("/api/v1"),
      "GET /api/v1",
      "GET /api/v1/unknown",
      "POST /api/v1/unknown/deeper",
      "GET /api/v1/models/some-id",
      "PUT /api/v1/models",
      "HEAD /api/v1/models",
      "OPTIONS /api/v1/deployments",
      // The same routes in another spelling
      "GET /api/%761/usage",
      "GET /api/v1/../v1/usage",
    ];
    expect(requests).toContain("GET /api/v1/usage");
    expect(requests).toContain("DELETE /api/v1/keys/some-id");

    for (const [who, headers, allowed] of [
      ["nobody", {}, []],
      ["an API key", apiKey, []],
      ["a made-up login", { Authorization: "Bearer made-up" }, []],
      ["a wrong internal secret", { "x-internal-secret": "test-gateway-secre" }, []],
      ["an empty internal secret", { "x-internal-secret": "" }, []],
      ["the Gateway", INTERNAL_SECRET, ["GET /api/v1/deployments", "GET /api/v1/models"]],
    ] as const) {
      const answered: string[] = [];
      for (const request of requests) {
        const response = await send(request, headers);
        if (response.status !== 401) {
          answered.push(request);
          continue;
        }
        const body = request.startsWith("HEAD") ? "" : '{"error":"Unauthorized"}';
        expect([who, request, await response.text()]).toEqual([who, request, body]);
      }
      expect([who, answered.sort()]).toEqual([who, [...allowed]]);
    }
  });

  test("an operator reads every list, and the Gateway reads the same models and deployments", async () => {
    const { login, send } = await startControlPlane();
    for (const list of [
      "adapters",
      "deployments",
      "jobs",
      "keys",
      "models",
      "providers",
      "usage",
    ]) {
      const response = await send(`GET /api/v1/${list}`, login);
      const body = (await response.json()) as Record<string, unknown[]>;
      expect([list, response.status, Object.keys(body)]).toEqual([list, 200, [list]]);

      if (list !== "models" && list !== "deployments") continue;
      expect(body[list]).not.toBeEmpty();
      const forGateway = await send(`GET /api/v1/${list}`, INTERNAL_SECRET);
      expect((await forGateway.json()) as unknown).toEqual(body);
    }
    expect((await send("GET /api/v1/unknown", login)).status).toBe(404);
  });

  test("a login that has ended opens nothing", async () => {
    const { db, login, send } = await startControlPlane();
    expect((await send("GET /api/v1/usage", login)).status).toBe(200);
    await db.update(session).set({ expiresAt: new Date(Date.now() - 1000) });
    expect((await send("GET /api/v1/usage", login)).status).toBe(401);
  });

  test("a route that is added later is closed as well", async () => {
    const { app, apiKey, login, send } = await startControlPlane();
    app.get("/api/v1/later", (c) => c.json({ userId: c.get("userId") }));
    for (const headers of [{}, apiKey, INTERNAL_SECRET]) {
      expect((await send("GET /api/v1/later", headers)).status).toBe(401);
    }
    const response = await send("GET /api/v1/later", login);
    expect(response.status).toBe(200);
    expect((await response.json()) as unknown).toEqual({ userId: expect.any(String) });
  });

  test("the health check stays open, and a login doesn't open the routes of the Gateway", async () => {
    const { login, send, routesUnder } = await startControlPlane();
    expect((await send("GET /health")).status).toBe(200);
    const internal = routesUnder("/internal");
    expect(internal).toContain("GET /internal/leases");
    for (const request of internal) {
      for (const headers of [{}, login]) {
        expect([request, (await send(request, headers)).status]).toEqual([request, 403]);
      }
    }
  });
});
