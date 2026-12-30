import { afterEach, describe, expect, test } from "bun:test";
import { apikey, bootstrapSchema, computeProviders, createDatabase, user } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { type AuthConfigOptions, createAuth } from "./auth.ts";
import vercelApp, { resetFluidComputeAppForTests } from "./index.ts";
import workerHandler, { type ControlPlaneWorkerEnv } from "./worker.ts";

const BASE_URL = "http://localhost:3001";
const PASSWORD = "strong-offline-password-123!";
const HOSTED_SECRETS = {
  BETTER_AUTH_SECRET: "hosted-accounts-secret-minimum-32-chars!!",
  INTERNAL_CONTROL_SECRET: "hosted-internal-secret",
};

type Send = (request: Request) => Response | Promise<Response>;

const cleanups: Array<() => unknown> = [];
afterEach(async () => {
  for (const cleanup of cleanups.splice(0).reverse()) await cleanup();
});

/** Sets environment variables until the test ends; `undefined` removes one. */
function setEnv(values: Record<string, string | undefined>) {
  for (const [name, value] of Object.entries(values)) {
    const before = process.env[name];
    cleanups.push(() => {
      if (before === undefined) delete process.env[name];
      else process.env[name] = before;
    });
    if (value === undefined) delete process.env[name];
    else process.env[name] = value;
  }
}

async function startControlPlane(options: Partial<AuthConfigOptions> = {}) {
  const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
  cleanups.push(close);
  await bootstrapSchema(db, pglite);
  const auth = createAuth(db, {
    baseURL: BASE_URL,
    secret: "test-secret-with-at-least-32-characters-long!!",
    ...options,
  });
  const app = createControlPlaneApp({
    db,
    auth,
    internalSharedSecret: "test-gateway-secret",
    credentialsEncryptionSecret: "test-credentials-key",
  });
  const send: Send = (request) => app.fetch(request);
  return { db, auth, send };
}

function post(send: Send, url: string, body: unknown, headers: Record<string, string> = {}) {
  return send(
    new Request(url, {
      method: "POST",
      headers: { "Content-Type": "application/json", ...headers },
      body: JSON.stringify(body),
    }),
  );
}

const signUp = (send: Send, email: string, baseUrl = BASE_URL) =>
  post(send, `${baseUrl}/api/auth/sign-up/email`, { name: "Someone", email, password: PASSWORD });

async function expectClosed(response: Response) {
  expect(response.status).toBe(403);
  const body = (await response.json()) as { code: string; message: string };
  expect(body.code).toBe("SIGN_UP_CLOSED");
  expect(body.message).toContain("ALLOW_SIGN_UP=1");
  return body;
}

/** Signs up a new operator and returns the header that carries their session. */
async function operator(send: Send, email: string) {
  const response = await signUp(send, email);
  expect(response.status).toBe(200);
  return { Authorization: `Bearer ${response.headers.get("set-auth-token")}` };
}

describe("Operator accounts", () => {
  test("the first account closes sign-up behind it", async () => {
    setEnv({ ALLOW_SIGN_UP: undefined });
    const { db, send } = await startControlPlane();

    expect((await signUp(send, "owner@example.com")).status).toBe(200);
    await expectClosed(await signUp(send, "stranger@example.com"));

    expect(await db.select({ email: user.email }).from(user)).toEqual([
      { email: "owner@example.com" },
    ]);
    const signIn = await post(send, `${BASE_URL}/api/auth/sign-in/email`, {
      email: "owner@example.com",
      password: PASSWORD,
    });
    expect(signIn.status).toBe(200);
  });

  test("a closed sign-up doesn't tell which emails have an account", async () => {
    setEnv({ ALLOW_SIGN_UP: undefined });
    const { send } = await startControlPlane();
    await operator(send, "owner@example.com");

    const known = await expectClosed(await signUp(send, "owner@example.com"));
    const unknown = await expectClosed(await signUp(send, "stranger@example.com"));
    expect(known).toEqual(unknown);
  });

  test("a closed sign-up stops every way of creating a user", async () => {
    setEnv({ ALLOW_SIGN_UP: undefined });
    const { db, auth, send } = await startControlPlane();
    await operator(send, "owner@example.com");

    const { internalAdapter } = await auth.$context;
    await expect(
      internalAdapter.createUser(
        { email: "stranger@example.com", name: "Stranger", emailVerified: false },
        { method: "email-password" },
      ),
    ).rejects.toThrow("Sign-up is closed");
    expect(await db.select().from(user)).toHaveLength(1);
  });

  test("allowSignUp lets teammates sign up", async () => {
    const { db, send } = await startControlPlane({ allowSignUp: true });
    for (const email of ["owner@example.com", "teammate@example.com", "another@example.com"]) {
      await operator(send, email);
    }
    expect(await db.select().from(user)).toHaveLength(3);
  });

  test("ALLOW_SIGN_UP opens sign-up only when it is 1", async () => {
    for (const [value, open] of [
      ["1", true],
      ["0", false],
      ["", false],
      ["false", false],
    ] as const) {
      setEnv({ ALLOW_SIGN_UP: value });
      const { send } = await startControlPlane();
      await operator(send, "owner@example.com");
      const second = await signUp(send, "teammate@example.com");
      if (open) expect(second.status).toBe(200);
      else await expectClosed(second);
    }
  });
});

describe("Operator accounts on each hosting entrypoint", () => {
  test("Vercel closes sign-up after the first account", async () => {
    setEnv({ ALLOW_SIGN_UP: undefined, DATABASE_URL: "memory://", ...HOSTED_SECRETS });
    resetFluidComputeAppForTests();
    cleanups.push(resetFluidComputeAppForTests);
    const send: Send = (request) => vercelApp.fetch(request);

    expect((await signUp(send, "owner@example.com")).status).toBe(200);
    await expectClosed(await signUp(send, "stranger@example.com"));
  });

  test("Cloudflare Workers reads ALLOW_SIGN_UP from its bindings, never from process.env", async () => {
    setEnv({ ALLOW_SIGN_UP: "1" });
    const env: ControlPlaneWorkerEnv = {
      // A local address gives one database per path, so this test has its own.
      DATABASE_URL: "memory://accounts-test",
      ...HOSTED_SECRETS,
    };
    const origin = "https://cp.workers.dev";
    const send: Send = (request) => workerHandler.fetch(request, env);
    const sendOpen: Send = (request) =>
      workerHandler.fetch(request, { ...env, ALLOW_SIGN_UP: "1" });

    expect((await signUp(send, "owner@example.com", origin)).status).toBe(200);
    await expectClosed(await signUp(send, "stranger@example.com", origin));
    expect((await signUp(sendOpen, "teammate@example.com", origin)).status).toBe(200);
    await expectClosed(await signUp(send, "stranger@example.com", origin));
  });

  // The Bun server decides in its start-up code, so these two start the real one.
  async function startServer(env: Record<string, string>) {
    const server = Bun.spawn([process.execPath, "src/server.ts"], {
      cwd: `${import.meta.dir}/..`,
      env: {
        PATH: process.env.PATH ?? "",
        HOME: process.env.HOME ?? "",
        CONTROL_PLANE_PORT: "0",
        DATABASE_URL: "memory://",
        ...env,
      },
      stdout: "pipe",
      stderr: "inherit",
    });
    cleanups.push(async () => {
      server.kill();
      await server.exited;
    });
    let output = "";
    const decoder = new TextDecoder();
    for await (const chunk of server.stdout) {
      output += decoder.decode(chunk, { stream: true });
      const url = output.match(/listening on (http:\S+)/)?.[1];
      if (url) return url;
    }
    throw new Error(`The server stopped before it listened: ${output}`);
  }

  test("the Bun server closes sign-up after the first account when nothing is seeded", async () => {
    const url = await startServer({ SEED_LOCAL_DEFAULTS: "0", ...HOSTED_SECRETS });
    expect((await signUp(fetch, "owner@example.com", url)).status).toBe(200);
    await expectClosed(await signUp(fetch, "stranger@example.com", url));
  }, 60_000);

  test("the Bun server keeps sign-up open while it seeds the local defaults", async () => {
    const url = await startServer({});
    expect((await signUp(fetch, "me@local.inference", url)).status).toBe(200);
    expect((await signUp(fetch, "bench@local.inference", url)).status).toBe(200);
  }, 60_000);
});

describe("Organization ids sent by an operator", () => {
  async function twoOrganizations() {
    const { db, send } = await startControlPlane({ allowSignUp: true });
    const owner = await operator(send, "owner@example.com");
    const other = await operator(send, "other@example.com");
    const create = async (session: Record<string, string>, slug: string) => {
      const response = await post(
        send,
        `${BASE_URL}/api/auth/organization/create`,
        { name: slug, slug },
        session,
      );
      expect(response.status).toBe(200);
      return ((await response.json()) as { id: string }).id;
    };
    return {
      db,
      send,
      other,
      ownersOrganization: await create(owner, "owners"),
      othersOrganization: await create(other, "others"),
    };
  }

  test("a key joins only an organization that its owner belongs to", async () => {
    const { db, send, other, ownersOrganization, othersOrganization } = await twoOrganizations();
    const issue = (organizationId: string) =>
      post(send, `${BASE_URL}/api/v1/keys`, { name: "laptop", organizationId }, other);

    const own = await issue(othersOrganization);
    expect(own.status).toBe(201);
    const { rawKey } = (await own.json()) as { rawKey: string };
    const verified = await post(
      send,
      `${BASE_URL}/internal/verify-key`,
      { token: rawKey },
      { "x-internal-secret": "test-gateway-secret" },
    );
    expect(await verified.json()).toMatchObject({ organizationId: othersOrganization });

    // Someone else's organization answers like one that doesn't exist.
    for (const organizationId of [ownersOrganization, "no-such-organization"]) {
      const refused = await issue(organizationId);
      expect(refused.status).toBe(400);
      expect(await refused.json()).toEqual({ error: `Unknown organization '${organizationId}'` });
    }
    expect(await db.select().from(apikey)).toHaveLength(1);
  });

  test("a provider joins only an organization that its registrant belongs to", async () => {
    const { db, send, other, ownersOrganization, othersOrganization } = await twoOrganizations();
    const register = (id: string, organizationId: string) =>
      post(
        send,
        `${BASE_URL}/api/v1/providers`,
        { id, name: id, kind: "remote-node", organizationId },
        other,
      );

    expect((await register("mine", othersOrganization)).status).toBe(201);
    for (const organizationId of [ownersOrganization, "no-such-organization"]) {
      const refused = await register("not-mine", organizationId);
      expect(refused.status).toBe(400);
      expect(await refused.json()).toEqual({ error: `Unknown organization '${organizationId}'` });
    }
    const rows = await db
      .select({ id: computeProviders.id, organizationId: computeProviders.organizationId })
      .from(computeProviders);
    expect(rows).toEqual([{ id: "mine", organizationId: othersOrganization }]);
  });
});
