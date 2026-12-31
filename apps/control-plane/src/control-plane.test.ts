import { describe, expect, test } from "bun:test";
import {
  apikey,
  bootstrapSchema,
  computeProviders,
  createDatabase,
  deployments,
  eq,
  models,
} from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import { decryptProviderCredentials, encryptProviderCredentials } from "./crypto.ts";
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
      const signUpRes = await app.request("http://localhost:3001/api/auth/sign-up/email", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          name: "Gianluca",
          email: "gianluca@inference.local",
          password: "strong-offline-password-123!",
        }),
      });
      expect(signUpRes.status).toBe(200);
      const signUpBody = (await signUpRes.json()) as {
        token: string;
        user: { id: string };
      };
      const bearerToken = signUpRes.headers.get("set-auth-token") ?? signUpBody.token;
      expect(bearerToken).toBeTruthy();
      const withLogin = { headers: { Authorization: `Bearer ${bearerToken}` } };

      // 3. Issue scoped `ngpu_sk_...` API key using Better Auth session Bearer token
      const createKeyRes = await app.request("http://localhost:3001/api/v1/keys", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          name: "opencode-macbook",
          allowedModels: ["qwen-coder"],
        }),
      });
      expect(createKeyRes.status).toBe(201);
      const keyData = (await createKeyRes.json()) as { rawKey: string };
      expect(keyData.rawKey.startsWith("ngpu_sk_")).toBe(true);

      // 4. Gateway verifies the issued `ngpu_sk_...` key via internal route
      const verifyRes = await app.request("http://localhost:3001/internal/verify-key", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({ token: keyData.rawKey }),
      });
      expect(verifyRes.status).toBe(200);
      const verifyBody = (await verifyRes.json()) as {
        valid: boolean;
        allowedModels: string[];
      };
      expect(verifyBody.valid).toBe(true);
      expect(verifyBody.allowedModels).toEqual(["qwen-coder"]);

      // 5. Gateway resolves deployment topology for `qwen-coder`
      const depRes = await app.request("http://localhost:3001/internal/deployments/qwen-coder", {
        headers: { "x-internal-secret": "test-gateway-secret" },
      });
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
      const createProvRes = await app.request("http://localhost:3001/api/v1/providers", {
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
      });
      expect(createProvRes.status).toBe(201);

      // Verify DB stores AES-256-GCM ciphertext at rest and never raw secret
      const [rawDbRow] = await db
        .select()
        .from(computeProviders)
        .where(eq(computeProviders.id, "runpod-eu-r2"));
      expect(rawDbRow?.encryptedCredentials?.startsWith("v1:")).toBe(true);
      expect(rawDbRow?.encryptedCredentials?.includes("rpa_super_secret_cloud_key")).toBe(false);

      // Verify GET /api/v1/providers redacts ciphertext & raw secrets, also for an operator
      const listProvRes = await app.request("http://localhost:3001/api/v1/providers", withLogin);
      expect(listProvRes.status).toBe(200);
      const listProvText = await listProvRes.text();
      expect(listProvText.includes("rpa_super_secret_cloud_key")).toBe(false);
      expect(listProvText.includes("encryptedCredentials")).toBe(false);
      const listProvJson = JSON.parse(listProvText) as {
        providers: Array<{ id: string; hasCredentials: boolean }>;
      };
      const foundRedacted = listProvJson.providers.find((p) => p.id === "runpod-eu-r2");
      expect(foundRedacted?.hasCredentials).toBe(true);

      // Register a cloud model + deployment targeting `runpod-eu-r2` and verify decrypted internal resolution
      const createModelRes = await app.request("http://localhost:3001/api/v1/models", {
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
      });
      expect(createModelRes.status).toBe(201);

      const createDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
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
      });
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
      expect(internalCloudDep.provider.credentials?.apiKey).toBe("rpa_super_secret_cloud_key");
      expect(internalCloudDep.provider.credentials?.s3AccessKeyId).toBe("r2-key-id");

      // 7. Gateway records usage events (with ttftMs and apiKeyId) and queries filtered usage
      const keyDataWithId = keyData as { id?: string; rawKey: string };
      expect(keyDataWithId.id).toBeTruthy();

      const usageRes1 = await app.request("http://localhost:3001/internal/usage", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({
          apiKeyId: keyDataWithId.id,
          modelId: "qwen-coder",
          deploymentId: depBody.deployment.id,
          promptTokens: 512,
          completionTokens: 128,
          ttftMs: 185,
          coldStartMs: 1420,
          totalLatencyMs: 2150,
        }),
      });
      expect(usageRes1.status).toBe(201);

      const usageRes2 = await app.request("http://localhost:3001/internal/usage", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({
          apiKeyId: "other-key-id",
          modelId: "qwen3-coder-30b",
          providerId: "mac-studio",
          engine: "splash",
          engineVersion: "splash/0.4.2",
          promptTokens: 1024,
          completionTokens: 256,
          cachedTokens: 768,
          promptTokPerSec: 1840.5,
          generationTokPerSec: 74.2,
          ttftMs: 92,
          coldStartMs: 0,
          totalLatencyMs: 640,
        }),
      });
      expect(usageRes2.status).toBe(201);

      const filteredByKeyRes = await app.request(
        `http://localhost:3001/api/v1/usage?apiKeyId=${encodeURIComponent(keyDataWithId.id!)}&limit=10`,
        withLogin,
      );
      expect(filteredByKeyRes.status).toBe(200);
      const filteredByKey = (await filteredByKeyRes.json()) as {
        usage: Array<{
          apiKeyId: string;
          modelId: string;
          promptTokens: number;
          completionTokens: number;
          ttftMs: number;
          coldStartMs: number;
        }>;
      };
      expect(filteredByKey.usage.length).toBe(1);
      expect(filteredByKey.usage[0]?.apiKeyId).toBe(keyDataWithId.id!);
      expect(filteredByKey.usage[0]?.modelId).toBe("qwen-coder");
      expect(filteredByKey.usage[0]?.promptTokens).toBe(512);
      expect(filteredByKey.usage[0]?.completionTokens).toBe(128);
      expect(filteredByKey.usage[0]?.ttftMs).toBe(185);

      const filteredByModelRes = await app.request(
        "http://localhost:3001/api/v1/usage?modelId=qwen3-coder-30b&limit=1",
        withLogin,
      );
      expect(filteredByModelRes.status).toBe(200);
      const filteredByModel = (await filteredByModelRes.json()) as {
        usage: Array<{
          modelId: string;
          providerId: string | null;
          engine: string | null;
          engineVersion: string | null;
          cachedTokens: number;
          promptTokPerSec: number;
          generationTokPerSec: number;
          ttftMs: number;
        }>;
      };
      expect(filteredByModel.usage.length).toBe(1);
      expect(filteredByModel.usage[0]?.modelId).toBe("qwen3-coder-30b");
      expect(filteredByModel.usage[0]?.providerId).toBe("mac-studio");
      expect(filteredByModel.usage[0]?.engine).toBe("splash");
      expect(filteredByModel.usage[0]?.engineVersion).toBe("splash/0.4.2");
      expect(filteredByModel.usage[0]?.cachedTokens).toBe(768);
      expect(filteredByModel.usage[0]?.promptTokPerSec).toBe(1840.5);
      expect(filteredByModel.usage[0]?.generationTokPerSec).toBe(74.2);
      expect(filteredByModel.usage[0]?.ttftMs).toBe(92);

      const filteredByEngineAndProvRes = await app.request(
        "http://localhost:3001/api/v1/usage?engine=splash&providerId=mac-studio",
        withLogin,
      );
      expect(filteredByEngineAndProvRes.status).toBe(200);
      const filteredByEngineAndProv = (await filteredByEngineAndProvRes.json()) as {
        usage: Array<{ modelId: string; engine: string | null; providerId: string | null }>;
      };
      expect(filteredByEngineAndProv.usage).toHaveLength(1);
      expect(filteredByEngineAndProv.usage[0]?.modelId).toBe("qwen3-coder-30b");

      const emptyEngineFilterRes = await app.request(
        "http://localhost:3001/api/v1/usage?engine=mlx",
        withLogin,
      );
      expect(emptyEngineFilterRes.status).toBe(200);
      const emptyEngineFilter = (await emptyEngineFilterRes.json()) as { usage: unknown[] };
      expect(emptyEngineFilter.usage).toHaveLength(0);

      const badLimitRes = await app.request(
        "http://localhost:3001/api/v1/usage?limit=0",
        withLogin,
      );
      expect(badLimitRes.status).toBe(400);

      // 8. Remote-node primary provider + ordered fallbackProviders + worker_leases CRUD
      const remoteProvRes = await app.request("http://localhost:3001/api/v1/providers", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "mac-studio-m2-ultra",
          name: "Home Mac Studio Standby Metal",
          kind: "remote-node",
          region: "lan",
        }),
      });
      expect(remoteProvRes.status).toBe(201);

      const hybridModelRes = await app.request("http://localhost:3001/api/v1/models", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "qwen3-hybrid",
          displayName: "Qwen3 Hybrid Standby -> Cloud Burst",
          hfRepo: "unsloth/Qwen3-8B-GGUF",
          s3Uri: "s3://r2-weights/Qwen3-8B-Q4_K_M.gguf",
        }),
      });
      expect(hybridModelRes.status).toBe(201);

      const hybridDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "dep-qwen3-hybrid",
          modelId: "qwen3-hybrid",
          providerId: "mac-studio-m2-ultra",
          fallbackProviderIds: ["runpod-eu-r2", "local-aws-emulator"],
          instanceType: "NVIDIA L40S",
          fallbackInstanceTypes: ["NVIDIA RTX A6000", "g6e.2xlarge"],
          minReplicas: 0,
          maxReplicas: 3,
          maxConcurrentPerWorker: 2,
          idleTimeoutSec: 300,
        }),
      });
      expect(hybridDepRes.status).toBe(201);

      const resolvedHybridRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen3-hybrid",
        { headers: { "x-internal-secret": "test-gateway-secret" } },
      );
      expect(resolvedHybridRes.status).toBe(200);
      const resolvedHybrid = (await resolvedHybridRes.json()) as {
        deployment: {
          fallbackProviderIds: string[];
          instanceType: string;
          fallbackInstanceTypes: string[];
          maxReplicas: number;
          maxConcurrentPerWorker: number;
        };
        provider: { id: string; kind: string };
        fallbackProviders: Array<{
          id: string;
          kind: string;
          credentials: { apiKey?: string } | null;
        }>;
      };
      expect(resolvedHybrid.provider.kind).toBe("remote-node");
      expect(resolvedHybrid.deployment.maxConcurrentPerWorker).toBe(2);
      expect(resolvedHybrid.fallbackProviders.map((p) => p.id)).toEqual([
        "runpod-eu-r2",
        "local-aws-emulator",
      ]);
      expect(resolvedHybrid.fallbackProviders[0]?.credentials?.apiKey).toBe(
        "rpa_super_secret_cloud_key",
      );

      // The instance types keep their order, and a deployment without a list has an empty one
      expect(resolvedHybrid.deployment).toMatchObject({
        instanceType: "NVIDIA L40S",
        fallbackInstanceTypes: ["NVIDIA RTX A6000", "g6e.2xlarge"],
      });
      const { deployments: listedDeployments } = (await (
        await app.request("http://localhost:3001/api/v1/deployments", withLogin)
      ).json()) as { deployments: Array<{ id: string; fallbackInstanceTypes: string[] }> };
      const listedTypes = new Map(listedDeployments.map((d) => [d.id, d.fallbackInstanceTypes]));
      expect(listedTypes.get("dep-qwen3-hybrid")).toEqual(["NVIDIA RTX A6000", "g6e.2xlarge"]);
      expect(listedTypes.get("dep-qwen-coder-local")).toEqual([]);

      // Persist, list, and delete a cloud worker lease
      const putLeaseRes = await app.request("http://localhost:3001/internal/leases", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({
          workerId: "wrk-lease-1",
          deploymentId: "dep-qwen3-hybrid",
          modelId: "qwen3-hybrid",
          providerId: "runpod-eu-r2",
          providerInstanceId: "pod-xyz-99",
          inferenceBaseUrl: "http://10.20.0.4:8080",
          idleTimeoutSec: 300,
        }),
      });
      expect(putLeaseRes.status).toBe(201);

      const getLeasesRes = await app.request("http://localhost:3001/internal/leases", {
        headers: { "x-internal-secret": "test-gateway-secret" },
      });
      expect(getLeasesRes.status).toBe(200);
      const getLeasesJson = (await getLeasesRes.json()) as {
        leases: Array<{
          workerId: string;
          providerInstanceId: string;
          provider: {
            id: string;
            credentials: { apiKey?: string } | null;
          } | null;
        }>;
      };
      expect(getLeasesJson.leases.length).toBe(1);
      expect(getLeasesJson.leases[0]?.workerId).toBe("wrk-lease-1");
      expect(getLeasesJson.leases[0]?.provider?.credentials?.apiKey).toBe(
        "rpa_super_secret_cloud_key",
      );

      const delLeaseRes = await app.request("http://localhost:3001/internal/leases/wrk-lease-1", {
        method: "DELETE",
        headers: { "x-internal-secret": "test-gateway-secret" },
      });
      expect(delLeaseRes.status).toBe(200);

      const afterDelLeases = (await (
        await app.request("http://localhost:3001/internal/leases", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as { leases: unknown[] };
      expect(afterDelLeases.leases.length).toBe(0);

      // 9. List redacted API keys & revoke key
      const listKeysRes = await app.request("http://localhost:3001/api/v1/keys", {
        headers: { Authorization: `Bearer ${bearerToken}` },
      });
      expect(listKeysRes.status).toBe(200);
      const listKeysText = await listKeysRes.text();
      expect(listKeysText.includes(keyData.rawKey)).toBe(false);
      const listKeysJson = JSON.parse(listKeysText) as {
        keys: Array<{ id: string; enabled: boolean; allowedModels: string[] }>;
      };
      expect(listKeysJson.keys.length).toBe(1);
      expect(listKeysJson.keys[0]?.id).toBe(keyDataWithId.id);
      expect(listKeysJson.keys[0]?.enabled).toBe(true);

      const revokeRes = await app.request(`http://localhost:3001/api/v1/keys/${keyDataWithId.id}`, {
        method: "DELETE",
        headers: { Authorization: `Bearer ${bearerToken}` },
      });
      expect(revokeRes.status).toBe(200);

      const verifyRevokedRes = await app.request("http://localhost:3001/internal/verify-key", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({ token: keyData.rawKey }),
      });
      const verifyRevokedJson = (await verifyRevokedRes.json()) as {
        valid: boolean;
      };
      expect(verifyRevokedJson.valid).toBe(false);

      // 10. Speculative decoding validation, LoRA adapter lifecycle, and adaptation jobs ledger
      const invalidDraftModelRes = await app.request("http://localhost:3001/api/v1/models", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "qwen3-bad-draft",
          displayName: "Qwen3 Missing Draft URI",
          hfRepo: "Qwen/Qwen3-30B",
          s3Uri: "s3://inference-weights/qwen3-30b.gguf",
          engineConfig: {
            contextLength: 32768,
            toolCallGrammar: true,
            cacheReuseTokens: 256,
            speculativeDecoding: {
              mode: "draft-simple",
            },
          },
        }),
      });
      expect(invalidDraftModelRes.status).toBe(400);

      const specModelRes = await app.request("http://localhost:3001/api/v1/models", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "qwen3-spec-lora",
          displayName: "Qwen3 Ngram + LoRA",
          hfRepo: "Qwen/Qwen3-8B",
          s3Uri: "s3://inference-weights/qwen3-8b.gguf",
          engineConfig: {
            contextLength: 32768,
            toolCallGrammar: true,
            cacheReuseTokens: 256,
            speculativeDecoding: {
              mode: "ngram-mod",
              nMin: 16,
              nMax: 48,
              nMatch: 12,
            },
          },
        }),
      });
      expect(specModelRes.status).toBe(201);

      const addAdapterRes = await app.request("http://localhost:3001/api/v1/adapters", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "lora-repo-style",
          name: "Repo Coding Style LoRA",
          baseModelId: "qwen3-spec-lora",
          s3Uri: "s3://inference-weights/adapters/lora-repo-style.gguf",
          defaultScale: 0.9,
        }),
      });
      expect(addAdapterRes.status).toBe(201);

      const otherAdapterRes = await app.request("http://localhost:3001/api/v1/adapters", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "lora-wrong-base",
          name: "Other Base LoRA",
          baseModelId: "qwen3-hybrid",
          s3Uri: "s3://inference-weights/adapters/other.gguf",
        }),
      });
      expect(otherAdapterRes.status).toBe(201);

      // Reject deployment binding an adapter targeting a different baseModelId
      const mismatchDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "dep-mismatch-lora",
          modelId: "qwen3-spec-lora",
          providerId: "mac-studio-m2-ultra",
          loraAdapters: [{ id: "lora-wrong-base" }],
        }),
      });
      expect(mismatchDepRes.status).toBe(400);

      const validLoraDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "dep-spec-lora",
          modelId: "qwen3-spec-lora",
          providerId: "mac-studio-m2-ultra",
          loraAdapters: [{ id: "lora-repo-style", scale: 0.75 }],
        }),
      });
      expect(validLoraDepRes.status).toBe(201);

      const resolvedLoraTopo = (await (
        await app.request("http://localhost:3001/internal/deployments/qwen3-spec-lora", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as {
        model: {
          engineConfig: {
            speculativeDecoding?: { mode: string; nMax?: number };
          };
        };
        loraAdapters: Array<{ id: string; s3Uri: string; scale: number }>;
      };
      expect(resolvedLoraTopo.model.engineConfig.speculativeDecoding?.mode).toBe("ngram-mod");
      expect(resolvedLoraTopo.model.engineConfig.speculativeDecoding?.nMax).toBe(48);
      expect(resolvedLoraTopo.loraAdapters).toEqual([
        {
          id: "lora-repo-style",
          s3Uri: "s3://inference-weights/adapters/lora-repo-style.gguf",
          scale: 0.75,
        },
      ]);

      const delOtherAdapterRes = await app.request(
        "http://localhost:3001/api/v1/adapters/lora-wrong-base",
        {
          method: "DELETE",
          headers: { Authorization: `Bearer ${bearerToken}` },
        },
      );
      expect(delOtherAdapterRes.status).toBe(200);

      // Adaptation jobs lifecycle
      const missingQuantJobRes = await app.request("http://localhost:3001/api/v1/jobs", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          kind: "imatrix-quantize",
          baseModelId: "qwen3-spec-lora",
          datasetS3Uri: "s3://inference-weights/corpora/calib.txt",
          outputS3Uri: "s3://inference-weights/out/qwen-imatrix.gguf",
        }),
      });
      expect(missingQuantJobRes.status).toBe(400);

      const createJobRes = await app.request("http://localhost:3001/api/v1/jobs", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "job-imatrix-1",
          kind: "imatrix-quantize",
          baseModelId: "qwen3-spec-lora",
          datasetS3Uri: "s3://inference-weights/corpora/calib.txt",
          outputS3Uri: "s3://inference-weights/out/qwen-imatrix.gguf",
          targetQuant: "Q4_K_M",
          params: { chunks: 16, allowRequantize: true },
        }),
      });
      expect(createJobRes.status).toBe(201);
      const createdJobBody = (await createJobRes.json()) as {
        id: string;
        job: { baseS3Uri: string; status: string };
      };
      expect(createdJobBody.job.baseS3Uri).toBe("s3://inference-weights/qwen3-8b.gguf");
      expect(createdJobBody.job.status).toBe("pending");

      const patchJobRes = await app.request("http://localhost:3001/api/v1/jobs/job-imatrix-1", {
        method: "PATCH",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          status: "promoted",
          baselineScorePct: 50,
          candidateScorePct: 100,
        }),
      });
      expect(patchJobRes.status).toBe(200);

      const promotedJobsRes = (await (
        await app.request("http://localhost:3001/api/v1/jobs?status=promoted", withLogin)
      ).json()) as {
        jobs: Array<{
          id: string;
          status: string;
          baselineScorePct: number;
          candidateScorePct: number;
        }>;
      };
      expect(promotedJobsRes.jobs.length).toBe(1);
      expect(promotedJobsRes.jobs[0]?.id).toBe("job-imatrix-1");
      expect(promotedJobsRes.jobs[0]?.candidateScorePct).toBe(100);

      // 11. Explicit provider targeting: provider-pinned API keys & ?providerId= topology resolution
      const unknownProvKeyRes = await app.request("http://localhost:3001/api/v1/keys", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          name: "invalid-provider-pin",
          allowedModels: ["qwen-coder"],
          providerId: "non-existent-provider",
        }),
      });
      expect(unknownProvKeyRes.status).toBe(400);

      const pinnedKeyRes = await app.request("http://localhost:3001/api/v1/keys", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          name: "pi-mac-studio",
          allowedModels: ["qwen-coder", "qwen3-hybrid"],
          providerId: "mac-studio-m2-ultra",
        }),
      });
      expect(pinnedKeyRes.status).toBe(201);
      const pinnedKeyBody = (await pinnedKeyRes.json()) as {
        id: string;
        providerId: string | null;
        rawKey: string;
      };
      expect(pinnedKeyBody.providerId).toBe("mac-studio-m2-ultra");

      const verifyPinnedRes = await app.request("http://localhost:3001/internal/verify-key", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": "test-gateway-secret",
        },
        body: JSON.stringify({ token: pinnedKeyBody.rawKey }),
      });
      expect(verifyPinnedRes.status).toBe(200);
      const verifyPinnedJson = (await verifyPinnedRes.json()) as {
        valid: boolean;
        allowedModels: string[];
        providerId: string | null;
      };
      expect(verifyPinnedJson.valid).toBe(true);
      expect(verifyPinnedJson.allowedModels).toEqual(["qwen-coder", "qwen3-hybrid"]);
      expect(verifyPinnedJson.providerId).toBe("mac-studio-m2-ultra");

      const keysWithPins = (await (
        await app.request("http://localhost:3001/api/v1/keys", {
          headers: { Authorization: `Bearer ${bearerToken}` },
        })
      ).json()) as {
        keys: Array<{ id: string; providerId: string | null }>;
      };
      expect(keysWithPins.keys.find((k) => k.id === pinnedKeyBody.id)?.providerId).toBe(
        "mac-studio-m2-ultra",
      );
      expect(keysWithPins.keys.find((k) => k.id === keyDataWithId.id)?.providerId).toBeNull();

      // Hybrid deployment ?providerId= promotes fallback provider with empty fallbackProviders
      const promotedFallbackRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen3-hybrid?providerId=runpod-eu-r2",
        { headers: { "x-internal-secret": "test-gateway-secret" } },
      );
      expect(promotedFallbackRes.status).toBe(200);
      const promotedFallback = (await promotedFallbackRes.json()) as {
        provider: {
          id: string;
          kind: string;
          credentials: { apiKey?: string; s3AccessKeyId?: string } | null;
        };
        fallbackProviders: unknown[];
      };
      expect(promotedFallback.provider.id).toBe("runpod-eu-r2");
      expect(promotedFallback.provider.kind).toBe("runpod");
      expect(promotedFallback.provider.credentials?.apiKey).toBe("rpa_super_secret_cloud_key");
      expect(promotedFallback.fallbackProviders).toEqual([]);

      // Hybrid deployment ?providerId= targeting remote-node inherits sibling S3/R2 credentials
      const targetedHybridMacRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen3-hybrid?providerId=mac-studio-m2-ultra",
        { headers: { "x-internal-secret": "test-gateway-secret" } },
      );
      expect(targetedHybridMacRes.status).toBe(200);
      const targetedHybridMac = (await targetedHybridMacRes.json()) as {
        provider: {
          id: string;
          kind: string;
          s3EndpointUrl: string | null;
          credentials: {
            s3EndpointUrl?: string;
            s3Region?: string;
            s3AccessKeyId?: string;
            s3SecretAccessKey?: string;
          } | null;
        };
        fallbackProviders: unknown[];
      };
      expect(targetedHybridMac.provider.id).toBe("mac-studio-m2-ultra");
      expect(targetedHybridMac.provider.s3EndpointUrl).toBe(
        "https://demo-acct.r2.cloudflarestorage.com",
      );
      expect(targetedHybridMac.provider.credentials?.s3Region).toBe("auto");
      expect(targetedHybridMac.provider.credentials?.s3AccessKeyId).toBe("r2-key-id");
      expect(targetedHybridMac.fallbackProviders).toEqual([]);

      // Multiple dedicated deployments for the same catalog model (`qwen-coder`)
      const secondQwenDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "dep-qwen-coder-mac",
          modelId: "qwen-coder",
          providerId: "mac-studio-m2-ultra",
          instanceType: "apple-m2-ultra",
          minReplicas: 0,
          maxReplicas: 1,
          idleTimeoutSec: 300,
        }),
      });
      expect(secondQwenDepRes.status).toBe(201);

      const defaultQwenDep = (await (
        await app.request("http://localhost:3001/internal/deployments/qwen-coder", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as {
        deployment: { id: string };
        provider: { id: string };
      };
      expect(defaultQwenDep.provider.id).toBe("local-aws-emulator");

      const targetedMacQwenDep = (await (
        await app.request(
          "http://localhost:3001/internal/deployments/qwen-coder?providerId=mac-studio-m2-ultra",
          { headers: { "x-internal-secret": "test-gateway-secret" } },
        )
      ).json()) as {
        deployment: { id: string; instanceType: string };
        provider: { id: string; kind: string };
        fallbackProviders: unknown[];
      };
      expect(targetedMacQwenDep.deployment.id).toBe("dep-qwen-coder-mac");
      expect(targetedMacQwenDep.deployment.instanceType).toBe("apple-m2-ultra");
      expect(targetedMacQwenDep.provider.id).toBe("mac-studio-m2-ultra");
      expect(targetedMacQwenDep.fallbackProviders).toEqual([]);

      const unconfiguredQwenProvRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen-coder?providerId=runpod-eu-r2",
        { headers: { "x-internal-secret": "test-gateway-secret" } },
      );
      expect(unconfiguredQwenProvRes.status).toBe(404);

      // 12. Thunderbolt multi-Mac gang:// provider validation and engine: "mlx" catalog support
      for (const invalidBody of [
        {
          id: "bad-gang-single",
          name: "Single Node Gang",
          kind: "remote-node",
          endpointUrl: "gang://mac-only-one",
        },
        {
          id: "bad-gang-dup",
          name: "Duplicate Node Gang",
          kind: "remote-node",
          endpointUrl: "gang://mac-0,mac-0",
        },
        {
          id: "bad-gang-transport",
          name: "Invalid Transport Gang",
          kind: "remote-node",
          endpointUrl: "gang://mac-0,mac-1?transport=infiniband",
        },
        {
          id: "bad-gang-kind",
          name: "Non-Remote Gang",
          kind: "runpod",
          endpointUrl: "gang://mac-0,mac-1",
        },
      ]) {
        const badRes = await app.request("http://localhost:3001/api/v1/providers", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify(invalidBody),
        });
        expect(badRes.status).toBe(400);
      }

      const gangProvRes = await app.request("http://localhost:3001/api/v1/providers", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "office-tb5-gang",
          name: "Two-Mac Studio Thunderbolt Gang",
          kind: "remote-node",
          endpointUrl: "gang://mac-studio-0,mac-studio-1?transport=auto",
          region: "lan",
        }),
      });
      expect(gangProvRes.status).toBe(201);

      const mlxModelRes = await app.request("http://localhost:3001/api/v1/models", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "qwen3-235b-mlx",
          displayName: "Qwen3 235B A22B MLX 4-bit",
          hfRepo: "mlx-community/Qwen3-235B-A22B-4bit",
          s3Uri: "s3://r2-weights/qwen3-235b-mlx.safetensors",
          format: "safetensors",
          engine: "mlx",
          vramRequiredMb: 114688,
        }),
      });
      expect(mlxModelRes.status).toBe(201);

      const gangDepRes = await app.request("http://localhost:3001/api/v1/deployments", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "dep-qwen3-235b-gang",
          modelId: "qwen3-235b-mlx",
          providerId: "office-tb5-gang",
          fallbackProviderIds: ["runpod-eu-r2"],
          instanceType: "apple-tb-gang",
          minReplicas: 0,
          maxReplicas: 1,
          idleTimeoutSec: 600,
        }),
      });
      expect(gangDepRes.status).toBe(201);

      const resolvedGangTopo = (await (
        await app.request("http://localhost:3001/internal/deployments/qwen3-235b-mlx", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as {
        model: { engine: string; format: string; vramRequiredMb: number };
        provider: { id: string; endpointUrl: string | null };
      };
      expect(resolvedGangTopo.model.engine).toBe("mlx");
      expect(resolvedGangTopo.model.format).toBe("safetensors");
      expect(resolvedGangTopo.model.vramRequiredMb).toBe(114688);
      expect(resolvedGangTopo.provider.id).toBe("office-tb5-gang");
      expect(resolvedGangTopo.provider.endpointUrl).toBe(
        "gang://mac-studio-0,mac-studio-1?transport=auto",
      );

      // 13. Catalog PATCH/DELETE routes & draft-dflash2 validation (preserving usage_events)
      const missingDflashUriRes = await app.request(
        "http://localhost:3001/api/v1/models/qwen-coder",
        {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({
            engineConfig: {
              speculativeDecoding: {
                mode: "draft-dflash2",
              },
            },
          }),
        },
      );
      expect(missingDflashUriRes.status).toBe(400);

      const unknownPatchRes = await app.request(
        "http://localhost:3001/api/v1/models/does-not-exist",
        {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({ vramRequiredMb: 8192 }),
        },
      );
      expect(unknownPatchRes.status).toBe(404);

      const patchQwenRes = await app.request("http://localhost:3001/api/v1/models/qwen-coder", {
        method: "PATCH",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          vramRequiredMb: 6144,
          engineConfig: {
            contextLength: 65536,
            speculativeDecoding: {
              mode: "draft-dflash2",
              draftModelS3Uri: "s3://inference-weights/dflash2-draft.gguf",
              nMax: 7,
              draftSampling: "probabilistic",
            },
            extraArgs: ["--reasoning-effort", "low"],
          },
        }),
      });
      expect(patchQwenRes.status).toBe(200);

      const resolvedPatchedQwen = (await (
        await app.request("http://localhost:3001/internal/deployments/qwen-coder", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as {
        model: {
          vramRequiredMb: number;
          engineConfig: {
            contextLength: number;
            toolCallGrammar: boolean;
            cacheReuseTokens: number;
            speculativeDecoding?: {
              mode: string;
              draftModelS3Uri?: string;
              nMax?: number;
              draftSampling?: string;
            };
            extraArgs?: string[];
          };
        };
      };
      expect(resolvedPatchedQwen.model.vramRequiredMb).toBe(6144);
      expect(resolvedPatchedQwen.model.engineConfig.contextLength).toBe(65536);
      expect(resolvedPatchedQwen.model.engineConfig.toolCallGrammar).toBe(true);
      expect(resolvedPatchedQwen.model.engineConfig.cacheReuseTokens).toBe(256);
      expect(resolvedPatchedQwen.model.engineConfig.speculativeDecoding).toEqual({
        mode: "draft-dflash2",
        draftModelS3Uri: "s3://inference-weights/dflash2-draft.gguf",
        nMax: 7,
        draftSampling: "probabilistic",
      });
      expect(resolvedPatchedQwen.model.engineConfig.extraArgs).toEqual([
        "--reasoning-effort",
        "low",
      ]);

      // Clearing speculativeDecoding via `null` preserves remaining engineConfig fields
      const clearSpecRes = await app.request("http://localhost:3001/api/v1/models/qwen-coder", {
        method: "PATCH",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          engine: "splash",
          engineConfig: {
            speculativeDecoding: null,
          },
        }),
      });
      expect(clearSpecRes.status).toBe(200);
      const clearedBody = (await clearSpecRes.json()) as {
        model: {
          engine: string;
          engineConfig: {
            contextLength: number;
            speculativeDecoding?: unknown;
            extraArgs?: string[];
          };
        };
      };
      expect(clearedBody.model.engine).toBe("splash");
      expect(clearedBody.model.engineConfig.contextLength).toBe(65536);
      expect(clearedBody.model.engineConfig.speculativeDecoding).toBeUndefined();
      expect(clearedBody.model.engineConfig.extraArgs).toEqual(["--reasoning-effort", "low"]);

      const splashModelRes = await app.request("http://localhost:3001/api/v1/models", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify({
          id: "qwen4-35b-splash",
          displayName: "Qwen4 35B A3B Splash",
          hfRepo: "unsloth/Qwen4-35B-A3B-GGUF",
          s3Uri: "s3://inference-weights/qwen4-35b-a3b-q4km.gguf",
          engine: "splash",
          vramRequiredMb: 26624,
        }),
      });
      expect(splashModelRes.status).toBe(201);

      const resolvedSplashQwen = (await (
        await app.request("http://localhost:3001/internal/deployments/qwen-coder", {
          headers: { "x-internal-secret": "test-gateway-secret" },
        })
      ).json()) as { model: { engine: string } };
      expect(resolvedSplashQwen.model.engine).toBe("splash");

      // Delete deployment (`DELETE /api/v1/deployments/:id`) and model (`DELETE /api/v1/models/:id`)
      const delDepRes = await app.request(
        "http://localhost:3001/api/v1/deployments/dep-qwen-coder-mac",
        {
          method: "DELETE",
          headers: { Authorization: `Bearer ${bearerToken}` },
        },
      );
      expect(delDepRes.status).toBe(200);
      const delDepRepeatRes = await app.request(
        "http://localhost:3001/api/v1/deployments/dep-qwen-coder-mac",
        {
          method: "DELETE",
          headers: { Authorization: `Bearer ${bearerToken}` },
        },
      );
      expect(delDepRepeatRes.status).toBe(404);

      // Deleting a model cascades its deployments while preserving historical usage_events
      const delModelRes = await app.request("http://localhost:3001/api/v1/models/qwen3-coder-30b", {
        method: "DELETE",
        headers: { Authorization: `Bearer ${bearerToken}` },
      });
      expect(delModelRes.status).toBe(200);
      const delModelRepeatRes = await app.request(
        "http://localhost:3001/api/v1/models/qwen3-coder-30b",
        {
          method: "DELETE",
          headers: { Authorization: `Bearer ${bearerToken}` },
        },
      );
      expect(delModelRepeatRes.status).toBe(404);
      const deletedTopoRes = await app.request(
        "http://localhost:3001/internal/deployments/qwen3-coder-30b",
        { headers: { "x-internal-secret": "test-gateway-secret" } },
      );
      expect(deletedTopoRes.status).toBe(404);

      const preservedUsageRes = (await (
        await app.request("http://localhost:3001/api/v1/usage?modelId=qwen3-coder-30b", withLogin)
      ).json()) as { usage: Array<{ modelId: string; promptTokens: number }> };
      expect(preservedUsageRes.usage.length).toBe(1);
      expect(preservedUsageRes.usage[0]?.promptTokens).toBe(1024);
    } finally {
      await close();
    }
  });

  test("seedDefaultLocalCatalog idempotently seeds bootstrap dev key and preserves revoked state across restarts", async () => {
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await bootstrapSchema(db, pglite);
      const auth = createAuth(db, {
        baseURL: "http://localhost:3001",
        secret: "test-secret-with-at-least-32-characters-long!!",
      });
      const rawDevKey = "ngpu_sk_local_dev_harness_key_0001";

      // 1. Two startup passes create only a single `apikey` row
      await seedDefaultLocalCatalog(db, auth, { bootstrapDevApiKey: rawDevKey });
      await seedDefaultLocalCatalog(db, auth, { bootstrapDevApiKey: rawDevKey });

      const app = createControlPlaneApp({
        db,
        auth,
        internalSharedSecret: "test-gateway-secret",
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
      });

      const initialRows = await db.select().from(apikey);
      expect(initialRows.length).toBe(1);
      expect(initialRows[0]?.enabled).toBe(true);

      const verifyBefore = (await (
        await app.request("http://localhost:3001/internal/verify-key", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "test-gateway-secret",
          },
          body: JSON.stringify({ token: rawDevKey }),
        })
      ).json()) as { valid: boolean };
      expect(verifyBefore.valid).toBe(true);

      // 2. Sign in as seeded operator and revoke the dev key
      const signInRes = await app.request("http://localhost:3001/api/auth/sign-in/email", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          email: "operator@local.inference",
          password: "local-operator-password-123!",
        }),
      });
      expect(signInRes.status).toBe(200);
      const signInBody = (await signInRes.json()) as { token: string };
      const operatorToken = signInRes.headers.get("set-auth-token") ?? signInBody.token;

      const revokeRes = await app.request(
        `http://localhost:3001/api/v1/keys/${initialRows[0]!.id}`,
        {
          method: "DELETE",
          headers: { Authorization: `Bearer ${operatorToken}` },
        },
      );
      expect(revokeRes.status).toBe(200);

      // 3. Re-running `seedDefaultLocalCatalog` on restart must NOT resurrect or duplicate the key
      await seedDefaultLocalCatalog(db, auth, { bootstrapDevApiKey: rawDevKey });

      const rowsAfterRestart = await db.select().from(apikey);
      expect(rowsAfterRestart.length).toBe(1);
      expect(rowsAfterRestart[0]?.enabled).toBe(false);

      const verifyAfterRestart = (await (
        await app.request("http://localhost:3001/internal/verify-key", {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            "x-internal-secret": "test-gateway-secret",
          },
          body: JSON.stringify({ token: rawDevKey }),
        })
      ).json()) as { valid: boolean };
      expect(verifyAfterRestart.valid).toBe(false);
    } finally {
      await close();
    }
  });

  test("bootstrapSchema idempotently migrates pre-existing deployments and usage_events tables and creates worker_leases, lora_adapters, and adaptation_jobs", async () => {
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await pglite!.exec(`
        CREATE TABLE "deployments" (
          "id" text PRIMARY KEY NOT NULL
        );
        CREATE TABLE "usage_events" (
          "id" text PRIMARY KEY NOT NULL,
          "api_key_id" text,
          "deployment_id" text REFERENCES "deployments"("id") ON DELETE SET NULL,
          "model_id" text NOT NULL,
          "worker_id" text,
          "prompt_tokens" integer NOT NULL DEFAULT 0,
          "completion_tokens" integer NOT NULL DEFAULT 0,
          "cold_start_ms" integer NOT NULL DEFAULT 0,
          "total_latency_ms" integer NOT NULL DEFAULT 0,
          "created_at" timestamp NOT NULL DEFAULT now()
        );
      `);
      await bootstrapSchema(db, pglite);
      const cols = await pglite!.query<{
        table_name: string;
        column_name: string;
      }>(
        `SELECT table_name, column_name FROM information_schema.columns WHERE table_name IN ('usage_events', 'deployments', 'worker_leases', 'lora_adapters', 'adaptation_jobs')`,
      );
      const pairs = new Set(cols.rows.map((r) => `${r.table_name}.${r.column_name}`));
      expect(pairs.has("usage_events.ttft_ms")).toBe(true);
      expect(pairs.has("usage_events.provider_id")).toBe(true);
      expect(pairs.has("usage_events.engine")).toBe(true);
      expect(pairs.has("usage_events.engine_version")).toBe(true);
      expect(pairs.has("usage_events.cached_tokens")).toBe(true);
      expect(pairs.has("usage_events.prompt_tok_per_sec")).toBe(true);
      expect(pairs.has("usage_events.generation_tok_per_sec")).toBe(true);
      expect(pairs.has("deployments.fallback_provider_ids")).toBe(true);
      expect(pairs.has("deployments.max_concurrent_per_worker")).toBe(true);
      expect(pairs.has("deployments.lora_adapters")).toBe(true);
      expect(pairs.has("worker_leases.worker_id")).toBe(true);
      expect(pairs.has("worker_leases.engine")).toBe(true);
      expect(pairs.has("lora_adapters.default_scale")).toBe(true);
      expect(pairs.has("adaptation_jobs.target_quant")).toBe(true);
    } finally {
      await close();
    }
  });

  test("a deployment from before an update keeps its instance type and has no fallbacks", async () => {
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await bootstrapSchema(db, pglite);
      await pglite!.exec(`
        ALTER TABLE "deployments" DROP COLUMN "fallback_instance_types";
        INSERT INTO "compute_providers" ("id", "name", "kind") VALUES ('runpod', 'RunPod', 'runpod');
        INSERT INTO "models" ("id", "display_name", "hf_repo", "s3_uri")
          VALUES ('qwen', 'Qwen', 'Qwen/Qwen3', 's3://weights/qwen.gguf');
        INSERT INTO "deployments" ("id", "model_id", "provider_id", "instance_type")
          VALUES ('dep', 'qwen', 'runpod', 'NVIDIA RTX A5000');
      `);
      // Without a PGlite client, it runs statement by statement as on a hosted database
      await bootstrapSchema(db, null);
      const app = createControlPlaneApp({
        db,
        auth: createAuth(db, { secret: "test-secret-with-at-least-32-characters-long!!" }),
        internalSharedSecret: "test-gateway-secret",
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
      });
      const headers = { "x-internal-secret": "test-gateway-secret" };
      const read = async (path: string) =>
        (await app.request(`http://localhost:3001${path}`, { headers })).json();

      const deployment = { instanceType: "NVIDIA RTX A5000", fallbackInstanceTypes: [] };
      expect(await read("/api/v1/deployments")).toMatchObject({ deployments: [deployment] });
      expect(await read("/internal/deployments/qwen")).toMatchObject({ deployment });
    } finally {
      await close();
    }
  });

  test("keeps the lease of a machine from its creation until the gateway deletes it", async () => {
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await bootstrapSchema(db, pglite);
      const credentialsKey = "test-provider-encryption-secret!!";
      const app = createControlPlaneApp({
        db,
        auth: createAuth(db, { secret: "test-secret-with-at-least-32-characters-long!!" }),
        internalSharedSecret: "test-gateway-secret",
        credentialsEncryptionSecret: credentialsKey,
      });
      await db.insert(computeProviders).values({
        id: "runpod",
        name: "RunPod",
        kind: "runpod",
        encryptedCredentials: await encryptProviderCredentials(
          { apiKey: "rp-key" },
          credentialsKey,
        ),
      });
      await db.insert(models).values({
        id: "qwen",
        displayName: "Qwen",
        hfRepo: "Qwen/Qwen3",
        s3Uri: "s3://weights/qwen.gguf",
      });
      await db.insert(deployments).values({ id: "dep", modelId: "qwen", providerId: "runpod" });

      const url = "http://localhost:3001/internal/leases";
      const headers = {
        "Content-Type": "application/json",
        "x-internal-secret": "test-gateway-secret",
      };
      const joinTokenHash = "0123456789abcdef".repeat(4);
      const write = async (lease: Record<string, string>) => {
        const body = JSON.stringify({
          workerId: "wrk-1",
          deploymentId: "dep",
          modelId: "qwen",
          providerId: "runpod",
          providerInstanceId: "pod-1",
          joinTokenHash,
          ...lease,
        });
        return (await app.request(url, { method: "POST", headers, body })).status;
      };
      const read = async () => {
        const answer = await app.request(url, { headers });
        return ((await answer.json()) as { leases: unknown[] }).leases;
      };

      // The machine has been created, and its worker has not joined yet
      expect(await write({})).toBe(201);
      expect(await read()).toMatchObject([
        { workerId: "wrk-1", deploymentId: "dep", inferenceBaseUrl: "", joinTokenHash },
      ]);

      const joined = { inferenceBaseUrl: "tunnel://wrk-1" };
      expect(await write(joined)).toBe(201);
      expect(await read()).toMatchObject([{ workerId: "wrk-1", joinTokenHash, ...joined }]);

      // Only a hash is taken, so that no token gets into the database by mistake
      expect(await write({ joinTokenHash: "join-token-itself" })).toBe(400);

      // The machine still has to be deleted, which needs the provider
      const withoutDeployment = {
        workerId: "wrk-1",
        deploymentId: null,
        providerInstanceId: "pod-1",
        provider: { id: "runpod", credentials: { apiKey: "rp-key" } },
      };
      await db.delete(deployments).where(eq(deployments.id, "dep"));
      expect(await read()).toMatchObject([withoutDeployment]);
      // The gateway may not know yet that the deployment has gone
      expect(await write(joined)).toBe(201);
      expect(await read()).toMatchObject([withoutDeployment]);

      const removal = await app.request(`${url}/wrk-1`, { method: "DELETE", headers });
      expect(removal.status).toBe(200);
      expect(await read()).toEqual([]);
    } finally {
      await close();
    }
  });

  // The first name comes from `bootstrapSchema`, the second one from `drizzle-kit push`
  test.each(["worker_leases_deployment_id_fkey", "worker_leases_deployment_id_deployments_id_fk"])(
    "a database that deleted leases with their deployment through %s keeps them after an update",
    async (oldKey) => {
      const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
      try {
        await pglite!.exec(`
          CREATE TABLE "deployments" ("id" text PRIMARY KEY NOT NULL);
          CREATE TABLE "worker_leases" (
            "worker_id" text PRIMARY KEY NOT NULL,
            "deployment_id" text CONSTRAINT "${oldKey}" REFERENCES "deployments"("id") ON DELETE CASCADE,
            "model_id" text NOT NULL,
            "provider_id" text NOT NULL,
            "provider_instance_id" text NOT NULL,
            "inference_base_url" text NOT NULL,
            "idle_timeout_sec" integer NOT NULL DEFAULT 600,
            "created_at" timestamp NOT NULL DEFAULT now(),
            "updated_at" timestamp NOT NULL DEFAULT now()
          );
          INSERT INTO "deployments" VALUES ('dep');
          INSERT INTO "worker_leases" VALUES ('wrk-1', 'dep', 'qwen', 'runpod', 'pod-1', 'tunnel://wrk-1');
        `);
        const keys = async () =>
          (
            await pglite!.query(`SELECT "oid", "conname" FROM "pg_constraint"
            WHERE "contype" = 'f' AND "conrelid" = '"worker_leases"'::regclass`)
          ).rows;

        // Without a PGlite client, it runs statement by statement as on a hosted database
        await bootstrapSchema(db, null);
        const updated = await keys();
        expect(updated).toMatchObject([{ conname: "worker_leases_deployment_id_fkey" }]);

        // On Cloudflare it can run for every request, so it must not touch the key again
        await bootstrapSchema(db, null);
        await bootstrapSchema(db, pglite);
        expect(await keys()).toEqual(updated);

        await db.delete(deployments).where(eq(deployments.id, "dep"));
        expect((await pglite!.query(`SELECT * FROM "worker_leases"`)).rows).toMatchObject([
          { worker_id: "wrk-1", deployment_id: null, join_token_hash: null },
        ]);
      } finally {
        await close();
      }
    },
  );
});
