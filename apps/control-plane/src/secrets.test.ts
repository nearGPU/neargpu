import { afterEach, describe, expect, test } from "bun:test";
import { join } from "node:path";
import vercelApp, { resetFluidComputeAppForTests } from "./index.ts";
import workerHandler, { type ControlPlaneWorkerEnv } from "./worker.ts";

// What a local server uses when a secret isn't set. Anyone can read these here.
const PUBLIC_AUTH_SECRET = "dev-only-neargpu-control-secret-min-32-chars!!";
const PUBLIC_INTERNAL_SECRET = "dev-internal-gateway-secret";

const SECRETS = {
  BETTER_AUTH_SECRET: "secrets-test-auth-secret-with-32-characters",
  INTERNAL_CONTROL_SECRET: "secrets-test-internal-secret",
  PROVIDER_CREDENTIALS_KEY: "secrets-test-credentials-key",
};
type Env = Partial<Record<keyof typeof SECRETS | "DATABASE_URL", string>>;

const HOSTS: Record<string, (env: Env, request: Request) => Promise<Response>> = {
  "Vercel Fluid Compute": async (env, request) => {
    const names = ["DATABASE_URL", ...Object.keys(SECRETS)] as (keyof Env)[];
    const saved = names.map((name) => [name, process.env[name]] as const);
    const set = (name: keyof Env, value: string | undefined) => {
      if (value === undefined) delete process.env[name];
      else process.env[name] = value;
    };
    for (const name of names) set(name, env[name]);
    resetFluidComputeAppForTests();
    try {
      return await vercelApp.fetch(request);
    } finally {
      for (const [name, value] of saved) set(name, value);
      resetFluidComputeAppForTests();
    }
  },
  "Cloudflare Workers": (env, request) =>
    workerHandler.fetch(request, env as ControlPlaneWorkerEnv),
};

function verifyKey(origin: string, internalSecret?: string) {
  return new Request(`${origin}/internal/verify-key`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      ...(internalSecret === undefined ? {} : { "x-internal-secret": internalSecret }),
    },
    body: JSON.stringify({ token: "ngpu_sk_nonexistent" }),
  });
}

const ORIGIN = "https://cp.example.com";
const UNUSABLE: [name: keyof typeof SECRETS, state: string, value: string | undefined][] = [
  ["INTERNAL_CONTROL_SECRET", "missing", undefined],
  ["INTERNAL_CONTROL_SECRET", "empty", ""],
  ["INTERNAL_CONTROL_SECRET", "blank", "  "],
  ["INTERNAL_CONTROL_SECRET", "the value from the source", PUBLIC_INTERNAL_SECRET],
  ["BETTER_AUTH_SECRET", "missing", undefined],
  ["BETTER_AUTH_SECRET", "empty", ""],
  ["BETTER_AUTH_SECRET", "the value from the source", PUBLIC_AUTH_SECRET],
  ["PROVIDER_CREDENTIALS_KEY", "empty", ""],
  ["PROVIDER_CREDENTIALS_KEY", "the value from the source", PUBLIC_AUTH_SECRET],
];

for (const [host, send] of Object.entries(HOSTS)) {
  describe(`secrets on ${host}`, () => {
    test.each(UNUSABLE)("refuses every request while %s is %s", async (name, _state, value) => {
      const env: Env = { DATABASE_URL: "memory://", ...SECRETS, [name]: value };
      const requests = [
        new Request(`${ORIGIN}/health`),
        new Request(`${ORIGIN}/api/v1/models`),
        verifyKey(ORIGIN, PUBLIC_INTERNAL_SECRET),
        verifyKey(ORIGIN, ""),
        verifyKey(ORIGIN, env.INTERNAL_CONTROL_SECRET),
      ];
      for (const request of requests) {
        const res = await send(env, request);
        expect(res.status).toBe(500);
        const { error } = (await res.json()) as { error: string };
        expect(error).toContain(name);
        for (const secret of Object.values(SECRETS)) expect(error).not.toContain(secret);
      }
    });

    test("names every missing secret at once, and only those", async () => {
      const res = await send({ DATABASE_URL: "memory://" }, new Request(`${ORIGIN}/health`));
      const { error } = (await res.json()) as { error: string };
      expect(error).toContain("BETTER_AUTH_SECRET");
      expect(error).toContain("INTERNAL_CONTROL_SECRET");
      expect(error).not.toContain("PROVIDER_CREDENTIALS_KEY");
    });

    test("works without PROVIDER_CREDENTIALS_KEY, and lets only the Gateway in", async () => {
      const { PROVIDER_CREDENTIALS_KEY: _, ...required } = SECRETS;
      const env: Env = { DATABASE_URL: "memory://", ...required };
      expect((await send(env, new Request(`${ORIGIN}/health`))).status).toBe(200);
      expect((await send(env, verifyKey(ORIGIN, SECRETS.INTERNAL_CONTROL_SECRET))).status).toBe(
        200,
      );
      for (const guess of [PUBLIC_INTERNAL_SECRET, "", undefined]) {
        expect((await send(env, verifyKey(ORIGIN, guess))).status).toBe(403);
      }
    });
  });
}

test("provider credentials are encrypted with PROVIDER_CREDENTIALS_KEY, or else with BETTER_AUTH_SECRET", async () => {
  const { PROVIDER_CREDENTIALS_KEY: ownKey, ...required } = SECRETS;
  // A local address gives one database per path, so these bindings share this one.
  const withoutKey = { DATABASE_URL: "memory://secrets-test", ...required };
  const sameKey = { ...withoutKey, PROVIDER_CREDENTIALS_KEY: SECRETS.BETTER_AUTH_SECRET };
  const otherKey = { ...withoutKey, PROVIDER_CREDENTIALS_KEY: ownKey };

  const post = async (path: string, body: unknown, token?: string) => {
    const headers = { "Content-Type": "application/json", Authorization: `Bearer ${token}` };
    const request = { method: "POST", headers, body: JSON.stringify(body) };
    const res = await workerHandler.fetch(new Request(ORIGIN + path, request), withoutKey);
    expect(res.ok).toBe(true);
    return (await res.json()) as { token: string };
  };
  const { token } = await post("/api/auth/sign-up/email", {
    email: "owner@example.com",
    password: "strong-offline-password-123!",
    name: "Owner",
  });
  const credentials = { apiKey: "cloud-api-key" };
  await post("/api/v1/providers", { id: "p", name: "p", kind: "runpod", credentials }, token);
  const s3Uri = "s3://bucket/m.gguf";
  await post(
    "/api/v1/models",
    { id: "m", displayName: "m", hfRepo: "org/m", s3Uri, vramRequiredMb: 4096 },
    token,
  );
  await post(
    "/api/v1/deployments",
    { id: "d", modelId: "m", providerId: "p", instanceType: "gpu" },
    token,
  );

  const resolve = (env: ControlPlaneWorkerEnv) =>
    workerHandler.fetch(
      new Request(`${ORIGIN}/internal/deployments/m`, {
        headers: { "x-internal-secret": SECRETS.INTERNAL_CONTROL_SECRET },
      }),
      env,
    );
  for (const env of [withoutKey, sameKey]) {
    const res = await resolve(env);
    expect(res.status).toBe(200);
    expect(await res.json()).toMatchObject({ provider: { credentials } });
  }
  expect((await resolve(otherKey)).status).toBe(500);
});

describe("secrets on the standalone server", () => {
  const running: Bun.Subprocess[] = [];
  afterEach(async () => {
    for (const server of running.splice(0)) {
      server.kill();
      await server.exited;
    }
  });

  /** Starts the server on a free port and returns its address, or how it ended without one. */
  async function start(env: Record<string, string>) {
    const server = Bun.spawn({
      cmd: [process.execPath, "src/server.ts"],
      cwd: join(import.meta.dir, ".."),
      env: {
        PATH: process.env.PATH,
        HOME: process.env.HOME,
        CONTROL_PLANE_PORT: "0",
        DATABASE_URL: "memory://",
        ...env,
      },
      stdout: "pipe",
      stderr: "pipe",
    });
    running.push(server);
    const errors = new Response(server.stderr).text();
    let printed = "";
    const decoder = new TextDecoder();
    for await (const chunk of server.stdout) {
      printed += decoder.decode(chunk, { stream: true });
      const address = printed.match(/listening on (http:\/\/\S+)/)?.[1];
      if (address) return { address };
    }
    return { exitCode: await server.exited, errors: await errors };
  }

  test("doesn't start without them unless it seeds the local defaults", async () => {
    const { address, exitCode, errors } = await start({
      SEED_LOCAL_DEFAULTS: "0",
      INTERNAL_CONTROL_SECRET: "",
    });
    expect(address).toBeUndefined();
    expect(exitCode).not.toBe(0);
    expect(errors).toContain("BETTER_AUTH_SECRET");
    expect(errors).toContain("INTERNAL_CONTROL_SECRET");
  }, 20_000);

  test("starts with them, and lets only the Gateway in", async () => {
    const { address } = await start({ SEED_LOCAL_DEFAULTS: "0", ...SECRETS });
    expect(address).toBeDefined();
    const allowed = await fetch(verifyKey(address!, SECRETS.INTERNAL_CONTROL_SECRET));
    expect(allowed.status).toBe(200);
    expect((await fetch(verifyKey(address!, PUBLIC_INTERNAL_SECRET))).status).toBe(403);
  }, 20_000);

  test("starts without any on a developer's machine, with the Gateway's default", async () => {
    const { address } = await start({});
    expect(address).toBeDefined();
    expect((await fetch(verifyKey(address!, PUBLIC_INTERNAL_SECRET))).status).toBe(200);
  }, 20_000);
});
