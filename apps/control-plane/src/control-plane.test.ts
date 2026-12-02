import { describe, expect, test } from "bun:test";
import {
  bootstrapSchema,
  computeProviders,
  createDatabase,
  eq,
} from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import {
  decryptProviderCredentials,
  encryptProviderCredentials,
} from "./crypto.ts";
import { seedDefaultLocalCatalog } from "./server.ts";

describe("AES-256-GCM Provider Credential Cipher", () => {
  test("encrypts with unique random IVs, decrypts round-trip, and rejects tampering or wrong secrets", async () => {
    const secret = "cipher-test-secret-key-32-bytes!!";
    const payload = {
      apiKey: "rp_live_secret_token_999",
      s3EndpointUrl: "https://acct123.r2.cloudflarestorage.com",
      s3AccessKeyId: "r2-access-key",
      s3SecretAccessKey: "r2-secret-key",
    };

    const ct1 = await encryptProviderCredentials(payload, secret);
    const ct2 = await encryptProviderCredentials(payload, secret);

    expect(ct1.startsWith("v1:")).toBe(true);
    expect(ct1).not.toBe(ct2);
    expect(ct1.includes("rp_live_secret_token_999")).toBe(false);

    const opened = await decryptProviderCredentials(ct1, secret);
    expect(opened).toEqual(payload);

    await expect(
      decryptProviderCredentials(ct1, "wrong-secret-key-32-bytes-long!!"),
    ).rejects.toThrow();

    const tampered = `${ct1.slice(0, -4)}AAAA`;
    await expect(decryptProviderCredentials(tampered, secret)).rejects.toThrow();
  });
});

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
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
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
      const signUpBody = (await signUpRes.json()) as {
        token: string;
        user: { id: string };
      };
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

      // 6. Register a RunPod cloud provider with encrypted API key + Cloudflare R2 storage override
      const createProvRes = await app.request(
        "http://localhost:3001/api/v1/providers",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({
            id: "runpod-eu-r2",
            name: "RunPod EU + Cloudflare R2",
            kind: "runpod",
            endpointUrl: "https://rest.runpod.io/v1",
            region: "eu-ro-1",
            credentials: {
              apiKey: "rpa_super_secret_cloud_key",
              s3EndpointUrl: "https://demo-acct.r2.cloudflarestorage.com",
              s3Region: "auto",
              s3AccessKeyId: "r2-key-id",
              s3SecretAccessKey: "r2-secret",
            },
          }),
        },
      );
      expect(createProvRes.status).toBe(201);

      // Verify DB stores AES-256-GCM ciphertext at rest and never raw secret
      const [rawDbRow] = await db
        .select()
        .from(computeProviders)
        .where(eq(computeProviders.id, "runpod-eu-r2"));
      expect(rawDbRow?.encryptedCredentials?.startsWith("v1:")).toBe(true);
      expect(
        rawDbRow?.encryptedCredentials?.includes("rpa_super_secret_cloud_key"),
      ).toBe(false);

      // Verify public GET /api/v1/providers redacts ciphertext & raw secrets
      const listProvRes = await app.request(
        "http://localhost:3001/api/v1/providers",
      );
      expect(listProvRes.status).toBe(200);
      const listProvText = await listProvRes.text();
      expect(listProvText.includes("rpa_super_secret_cloud_key")).toBe(false);
      expect(listProvText.includes("encryptedCredentials")).toBe(false);
      const listProvJson = JSON.parse(listProvText) as {
        providers: Array<{ id: string; hasCredentials: boolean }>;
      };
      const foundRedacted = listProvJson.providers.find(
        (p) => p.id === "runpod-eu-r2",
      );
      expect(foundRedacted?.hasCredentials).toBe(true);

      // Register a cloud model + deployment targeting `runpod-eu-r2` and verify decrypted internal resolution
      const createModelRes = await app.request(
        "http://localhost:3001/api/v1/models",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({
            id: "qwen3-coder-30b",
            displayName: "Qwen3 Coder 30B A3B",
            hfRepo: "unsloth/Qwen3-Coder-30B-A3B-Instruct-GGUF",
            s3Uri: "s3://r2-weights/Qwen3-Coder-30B-A3B-Q4_K_M.gguf",
            format: "gguf",
            engine: "llama-server",
            vramRequiredMb: 24576,
          }),
        },
      );
      expect(createModelRes.status).toBe(201);

      const createDepRes = await app.request(
        "http://localhost:3001/api/v1/deployments",
        {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({
            id: "dep-qwen3-30b-runpod",
            modelId: "qwen3-coder-30b",
            providerId: "runpod-eu-r2",
            instanceType: "NVIDIA RTX A6000",
            minReplicas: 0,
            maxReplicas: 4,
            idleTimeoutSec: 900,
          }),
        },
      );
      expect(createDepRes.status).toBe(201);

      const internalCloudDepRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen3-coder-30b",
        {
          headers: { "x-internal-secret": "test-gateway-secret" },
        },
      );
      expect(internalCloudDepRes.status).toBe(200);
      const internalCloudDep = (await internalCloudDepRes.json()) as {
        provider: {
          kind: string;
          s3EndpointUrl: string | null;
          credentials: { apiKey?: string; s3AccessKeyId?: string } | null;
        };
      };
      expect(internalCloudDep.provider.kind).toBe("runpod");
      expect(internalCloudDep.provider.s3EndpointUrl).toBe(
        "https://demo-acct.r2.cloudflarestorage.com",
      );
      expect(internalCloudDep.provider.credentials?.apiKey).toBe(
        "rpa_super_secret_cloud_key",
      );
      expect(internalCloudDep.provider.credentials?.s3AccessKeyId).toBe(
        "r2-key-id",
      );

      // 7. Gateway records usage event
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
