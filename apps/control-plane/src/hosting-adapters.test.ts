import { describe, expect, test } from "bun:test";
import { createDatabase } from "@neargpu/db";
import vercelApp, { resetFluidComputeAppForTests } from "./index.ts";
import workerHandler, { type ControlPlaneWorkerEnv } from "./worker.ts";

describe("Cloud Hosting Entrypoints (Vercel Fluid Compute & Cloudflare Workers)", () => {
  test("selects Neon HTTP adapter for postgresql:// URLs without opening network sockets at init", () => {
    const handle = createDatabase({
      databaseUrl:
        "postgresql://user:pass@ep-cool-cloud-123456.eu-central-1.aws.neon.tech/neondb?sslmode=require",
    });
    expect(handle.kind).toBe("neon");
    expect(handle.pglite).toBeNull();
  });

  test("Cloudflare Workers handler isolates per-request env bindings without reading process.env", async () => {
    const savedEnv = {
      DATABASE_URL: process.env.DATABASE_URL,
      BETTER_AUTH_SECRET: process.env.BETTER_AUTH_SECRET,
      INTERNAL_CONTROL_SECRET: process.env.INTERNAL_CONTROL_SECRET,
      PROVIDER_CREDENTIALS_KEY: process.env.PROVIDER_CREDENTIALS_KEY,
    };
    delete process.env.DATABASE_URL;
    delete process.env.BETTER_AUTH_SECRET;
    delete process.env.INTERNAL_CONTROL_SECRET;
    delete process.env.PROVIDER_CREDENTIALS_KEY;

    try {
      const envA: ControlPlaneWorkerEnv = {
        DATABASE_URL: "memory://",
        BETTER_AUTH_SECRET: "worker-env-a-secret-minimum-32-chars!!",
        INTERNAL_CONTROL_SECRET: "worker-internal-secret-A",
        PROVIDER_CREDENTIALS_KEY: "worker-cred-cipher-key-A-32bytes!",
      };
      const envB: ControlPlaneWorkerEnv = {
        DATABASE_URL: "memory://",
        BETTER_AUTH_SECRET: "worker-env-b-secret-minimum-32-chars!!",
        INTERNAL_CONTROL_SECRET: "worker-internal-secret-B",
        PROVIDER_CREDENTIALS_KEY: "worker-cred-cipher-key-B-32bytes!",
      };

      // Health & Auth OK on Worker entrypoint
      const healthRes = await workerHandler.fetch(
        new Request("https://cp.workers.dev/health"),
        envA,
      );
      expect(healthRes.status).toBe(200);

      const authOkRes = await workerHandler.fetch(
        new Request("https://cp.workers.dev/api/auth/ok"),
        envA,
      );
      expect(authOkRes.status).toBe(200);

      // Verify per-request internal secret isolation between envA and envB
      const allowedOnA = await workerHandler.fetch(
        new Request("https://cp.workers.dev/internal/verify-key", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "worker-internal-secret-A",
          },
          body: JSON.stringify({ token: "ngpu_sk_nonexistent" }),
        }),
        envA,
      );
      expect(allowedOnA.status).toBe(200);

      const rejectedOnB = await workerHandler.fetch(
        new Request("https://cp.workers.dev/internal/verify-key", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "worker-internal-secret-A",
          },
          body: JSON.stringify({ token: "ngpu_sk_nonexistent" }),
        }),
        envB,
      );
      expect(rejectedOnB.status).toBe(403);
    } finally {
      if (savedEnv.DATABASE_URL !== undefined) process.env.DATABASE_URL = savedEnv.DATABASE_URL;
      if (savedEnv.BETTER_AUTH_SECRET !== undefined)
        process.env.BETTER_AUTH_SECRET = savedEnv.BETTER_AUTH_SECRET;
      if (savedEnv.INTERNAL_CONTROL_SECRET !== undefined)
        process.env.INTERNAL_CONTROL_SECRET = savedEnv.INTERNAL_CONTROL_SECRET;
      if (savedEnv.PROVIDER_CREDENTIALS_KEY !== undefined)
        process.env.PROVIDER_CREDENTIALS_KEY = savedEnv.PROVIDER_CREDENTIALS_KEY;
    }
  });

  test("Vercel Fluid Compute default Hono entrypoint serves health, auth, and catalog routes", async () => {
    resetFluidComputeAppForTests();
    const env = {
      DATABASE_URL: "memory://",
      BETTER_AUTH_SECRET: "vercel-env-secret-minimum-32-chars!!",
      INTERNAL_CONTROL_SECRET: "vercel-internal-secret",
    };
    const saved = Object.keys(env).map((name) => [name, process.env[name]] as const);
    Object.assign(process.env, env);
    try {
      const res = await vercelApp.fetch(new Request("https://inference-cp.vercel.app/health"));
      expect(res.status).toBe(200);

      const listModels = (headers: Record<string, string>) =>
        vercelApp.fetch(new Request("https://inference-cp.vercel.app/api/v1/models", { headers }));
      expect((await listModels({ "x-internal-secret": "vercel-internal-secret" })).status).toBe(
        200,
      );
      expect((await listModels({})).status).toBe(401);
    } finally {
      for (const [name, value] of saved) {
        if (value === undefined) delete process.env[name];
        else process.env[name] = value;
      }
      resetFluidComputeAppForTests();
    }
  });
});
