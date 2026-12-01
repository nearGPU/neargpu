import { describe, expect, test } from "bun:test";
import { bootstrapSchema, createDatabase } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import { seedDefaultLocalCatalog } from "./server.ts";

describe("Portable Control Plane (Better Auth + Drizzle + PGlite Offline)", () => {
  test("signs up user, creates organization, issues scoped ngpu_sk_ key, verifies key, and resolves deployment spec", async () => {
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await bootstrapSchema(db, pglite);
      const auth = createAuth(db, {
        baseURL: "http://localhost:3001",
        secret: "test-secret-with-at-least-32-characters-long!!",
      });
      await seedDefaultLocalCatalog(db, auth);
      const app = createControlPlaneApp({
        db,
        auth,
        internalSharedSecret: "test-gateway-secret",
      });

      // 1. Health check
      const healthRes = await app.request("http://localhost:3001/health");
      expect(healthRes.status).toBe(200);

      // 2. Better Auth Sign-Up (returns Bearer token via bearer() plugin)
      const signUpRes = await app.request(
        "http://localhost:3001/api/auth/sign-up/email",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            name: "Gianluca",
            email: "gianluca@inference.local",
            password: "strong-offline-password-123!",
          }),
        },
      );
      expect(signUpRes.status).toBe(200);
      const signUpBody = (await signUpRes.json()) as { token: string; user: { id: string } };
      const bearerToken =
        signUpRes.headers.get("set-auth-token") ?? signUpBody.token;
      expect(bearerToken).toBeTruthy();

      // 3. Issue scoped `ngpu_sk_...` API key using Better Auth session Bearer token
      const createKeyRes = await app.request(
        "http://localhost:3001/api/v1/keys",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({
            name: "opencode-macbook",
            allowedModels: ["qwen-coder"],
          }),
        },
      );
      expect(createKeyRes.status).toBe(201);
      const keyData = (await createKeyRes.json()) as { rawKey: string };
      expect(keyData.rawKey.startsWith("ngpu_sk_")).toBe(true);

      // 4. Gateway verifies the issued `ngpu_sk_...` key via internal route
      const verifyRes = await app.request(
        "http://localhost:3001/internal/verify-key",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "test-gateway-secret",
          },
          body: JSON.stringify({ token: keyData.rawKey }),
        },
      );
      expect(verifyRes.status).toBe(200);
      const verifyBody = (await verifyRes.json()) as {
        valid: boolean;
        allowedModels: string[];
      };
      expect(verifyBody.valid).toBe(true);
      expect(verifyBody.allowedModels).toEqual(["qwen-coder"]);

      // 5. Gateway resolves deployment topology for `qwen-coder`
      const depRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen-coder",
        {
          headers: { "x-internal-secret": "test-gateway-secret" },
        },
      );
      expect(depRes.status).toBe(200);
      const depBody = (await depRes.json()) as {
        deployment: { id: string; minReplicas: number };
        model: { s3Uri: string; engine: string };
        provider: { kind: string; endpointUrl: string };
      };
      expect(depBody.deployment.minReplicas).toBe(0);
      expect(depBody.model.engine).toBe("llama-server");
      expect(depBody.provider.kind).toBe("aws-ec2");
      expect(depBody.provider.endpointUrl).toBe("https://127.0.0.1:9297");

      // 6. Gateway records usage event
      const usageRes = await app.request(
        "http://localhost:3001/internal/usage",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "test-gateway-secret",
          },
          body: JSON.stringify({
            modelId: "qwen-coder",
            deploymentId: depBody.deployment.id,
            promptTokens: 512,
            completionTokens: 128,
            coldStartMs: 1420,
            totalLatencyMs: 2150,
          }),
        },
      );
      expect(usageRes.status).toBe(201);
    } finally {
      await close();
    }
  });
});
