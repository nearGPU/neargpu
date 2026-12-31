import { describe, expect, test } from "bun:test";
import { bootstrapSchema, createDatabase } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import { seedDefaultLocalCatalog } from "./server.ts";

const BASE_URL = "http://localhost:3001";
const BODY_LIMIT_BYTES = 256 * 1024;
const ARRAY_CAPS = {
  allowedModels: 256,
  extraArgs: 512,
  fallbackProviderIds: 32,
  fallbackInstanceTypes: 32,
  loraAdapters: 32,
} as const;
// Far above every cap, yet small enough (about 200 KB of JSON) to stay under the
// body limit, so the request reaches schema validation.
const OVERSIZED_LENGTH = 100_000;

interface FlattenedError {
  formErrors: string[];
  fieldErrors: Record<string, string[] | undefined>;
}

interface SignedInApp {
  app: ReturnType<typeof createControlPlaneApp>;
  bearerToken: string;
  postJson: (path: string, body: unknown) => Promise<Response>;
}

async function withSignedInApp(run: (ctx: SignedInApp) => Promise<void>) {
  const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
  try {
    await bootstrapSchema(db, pglite);
    const auth = createAuth(db, {
      baseURL: BASE_URL,
      secret: "test-secret-with-at-least-32-characters-long!!",
    });
    await seedDefaultLocalCatalog(db, auth);
    const app = createControlPlaneApp({
      db,
      auth,
      internalSharedSecret: "test-gateway-secret",
      credentialsEncryptionSecret: "test-provider-encryption-secret!!",
    });

    const signUpRes = await app.request(`${BASE_URL}/api/auth/sign-up/email`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: "Limits Tester",
        email: "limits@inference.local",
        password: "strong-offline-password-123!",
      }),
    });
    expect(signUpRes.status).toBe(200);
    const signUpBody = (await signUpRes.json()) as { token: string };
    const bearerToken = signUpRes.headers.get("set-auth-token") ?? signUpBody.token;
    expect(bearerToken).toBeTruthy();

    const postJson = async (path: string, body: unknown) =>
      app.request(`${BASE_URL}${path}`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: JSON.stringify(body),
      });

    await run({ app, bearerToken, postJson });
  } finally {
    await close();
  }
}

async function expectSingleSizeIssue(res: Response, field: string, cap: number) {
  expect(res.status).toBe(400);
  const { error } = (await res.json()) as { error: FlattenedError };
  const issueCount =
    error.formErrors.length +
    Object.values(error.fieldErrors).reduce((sum, messages) => sum + (messages?.length ?? 0), 0);
  expect(issueCount).toBe(1);
  expect(error.fieldErrors[field]).toHaveLength(1);
  expect(error.fieldErrors[field]?.[0]).toContain(String(cap));
}

// A JSON object of exactly `bytes` bytes: `extra` plus an ASCII `padding` field
// that the route schemas strip.
function paddedJson(bytes: number, extra: Record<string, unknown>): string {
  const empty = JSON.stringify({ ...extra, padding: "" });
  return JSON.stringify({
    ...extra,
    padding: "a".repeat(bytes - empty.length),
  });
}

function chunkedStream(text: string, chunkBytes = 64 * 1024) {
  const bytes = new TextEncoder().encode(text);
  return new ReadableStream<Uint8Array>({
    start(controller) {
      for (let offset = 0; offset < bytes.length; offset += chunkBytes) {
        controller.enqueue(bytes.subarray(offset, offset + chunkBytes));
      }
      controller.close();
    },
  });
}

const modelBody = (id: string, extraArgs: unknown[]) => ({
  id,
  displayName: `Model ${id}`,
  hfRepo: "unsloth/Qwen3-4B-Instruct-2507-GGUF",
  s3Uri: `s3://inference-weights/${id}.gguf`,
  engineConfig: { extraArgs },
});

const deploymentBody = (id: string, extra: Record<string, unknown>) => ({
  id,
  modelId: "qwen-coder",
  providerId: "local-aws-emulator",
  ...extra,
});

describe("Control Plane request limits", () => {
  test("rejects an oversized array in each capped field with a single size issue", async () => {
    await withSignedInApp(async ({ app, bearerToken, postJson }) => {
      const oversized = Array.from({ length: OVERSIZED_LENGTH }, () => 0);

      await expectSingleSizeIssue(
        await postJson("/api/v1/keys", {
          name: "oversized-key",
          allowedModels: oversized,
        }),
        "allowedModels",
        ARRAY_CAPS.allowedModels,
      );

      await expectSingleSizeIssue(
        await postJson("/api/v1/models", modelBody("oversized-model", oversized)),
        "engineConfig",
        ARRAY_CAPS.extraArgs,
      );

      await expectSingleSizeIssue(
        await app.request(`${BASE_URL}/api/v1/models/qwen-coder`, {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${bearerToken}`,
          },
          body: JSON.stringify({ engineConfig: { extraArgs: oversized } }),
        }),
        "engineConfig",
        ARRAY_CAPS.extraArgs,
      );

      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-oversized-fallbacks", {
            fallbackProviderIds: oversized,
          }),
        ),
        "fallbackProviderIds",
        ARRAY_CAPS.fallbackProviderIds,
      );

      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-oversized-types", { fallbackInstanceTypes: oversized }),
        ),
        "fallbackInstanceTypes",
        ARRAY_CAPS.fallbackInstanceTypes,
      );

      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-oversized-loras", { loraAdapters: oversized }),
        ),
        "loraAdapters",
        ARRAY_CAPS.loraAdapters,
      );
    });
  });

  test("accepts each capped array at exactly the cap and rejects cap + 1", async () => {
    await withSignedInApp(async ({ postJson }) => {
      const ids = (prefix: string, count: number) =>
        Array.from({ length: count }, (_, i) => `${prefix}-${i}`);

      // allowedModels on POST /api/v1/keys
      const atCapKey = await postJson("/api/v1/keys", {
        name: "key-at-cap",
        allowedModels: ids("model", ARRAY_CAPS.allowedModels),
      });
      expect(atCapKey.status).toBe(201);
      await expectSingleSizeIssue(
        await postJson("/api/v1/keys", {
          name: "key-over-cap",
          allowedModels: ids("model", ARRAY_CAPS.allowedModels + 1),
        }),
        "allowedModels",
        ARRAY_CAPS.allowedModels,
      );

      // engineConfig.extraArgs on POST /api/v1/models
      const atCapModel = await postJson(
        "/api/v1/models",
        modelBody("model-args-at-cap", ids("--arg", ARRAY_CAPS.extraArgs)),
      );
      expect(atCapModel.status).toBe(201);
      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/models",
          modelBody("model-args-over-cap", ids("--arg", ARRAY_CAPS.extraArgs + 1)),
        ),
        "engineConfig",
        ARRAY_CAPS.extraArgs,
      );

      // fallbackProviderIds on POST /api/v1/deployments
      const atCapFallbacks = await postJson(
        "/api/v1/deployments",
        deploymentBody("dep-fallbacks-at-cap", {
          fallbackProviderIds: ids("provider", ARRAY_CAPS.fallbackProviderIds),
        }),
      );
      expect(atCapFallbacks.status).toBe(201);
      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-fallbacks-over-cap", {
            fallbackProviderIds: ids("provider", ARRAY_CAPS.fallbackProviderIds + 1),
          }),
        ),
        "fallbackProviderIds",
        ARRAY_CAPS.fallbackProviderIds,
      );

      // fallbackInstanceTypes on POST /api/v1/deployments
      const atCapTypes = await postJson(
        "/api/v1/deployments",
        deploymentBody("dep-types-at-cap", {
          fallbackInstanceTypes: ids("type", ARRAY_CAPS.fallbackInstanceTypes),
        }),
      );
      expect(atCapTypes.status).toBe(201);
      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-types-over-cap", {
            fallbackInstanceTypes: ids("type", ARRAY_CAPS.fallbackInstanceTypes + 1),
          }),
        ),
        "fallbackInstanceTypes",
        ARRAY_CAPS.fallbackInstanceTypes,
      );

      // loraAdapters on POST /api/v1/deployments (every binding must name a registered adapter)
      const adapterIds = ids("lora", ARRAY_CAPS.loraAdapters);
      for (const id of adapterIds) {
        const res = await postJson("/api/v1/adapters", {
          id,
          name: `Adapter ${id}`,
          baseModelId: "qwen-coder",
          s3Uri: `s3://inference-weights/adapters/${id}.gguf`,
        });
        expect(res.status).toBe(201);
      }
      const bindings = adapterIds.map((id) => ({ id, scale: 0.5 }));
      const atCapLoras = await postJson(
        "/api/v1/deployments",
        deploymentBody("dep-loras-at-cap", { loraAdapters: bindings }),
      );
      expect(atCapLoras.status).toBe(201);
      await expectSingleSizeIssue(
        await postJson(
          "/api/v1/deployments",
          deploymentBody("dep-loras-over-cap", {
            loraAdapters: [...bindings, { id: adapterIds[0], scale: 0.5 }],
          }),
        ),
        "loraAdapters",
        ARRAY_CAPS.loraAdapters,
      );
    });
  });

  test("rejects a fallback instance type without a name, and creates no deployment", async () => {
    await withSignedInApp(async ({ app, bearerToken, postJson }) => {
      const unnamed = deploymentBody("dep-unnamed", { fallbackInstanceTypes: ["g6.xlarge", ""] });
      const res = await postJson("/api/v1/deployments", unnamed);
      expect(res.status).toBe(400);
      const { error } = (await res.json()) as { error: FlattenedError };
      expect(Object.keys(error.fieldErrors)).toEqual(["fallbackInstanceTypes"]);

      const list = await app.request(`${BASE_URL}/api/v1/deployments`, {
        headers: { Authorization: `Bearer ${bearerToken}` },
      });
      const listed = await list.text();
      expect(listed).toContain("dep-qwen-coder-local");
      expect(listed).not.toContain("dep-unnamed");
    });
  });

  test("rejects a request body over the limit with 413 before the route reads it", async () => {
    await withSignedInApp(async ({ app, bearerToken }) => {
      const overLimit = paddedJson(BODY_LIMIT_BYTES + 1, { name: "big-key" });
      const atLimit = paddedJson(BODY_LIMIT_BYTES, { name: "limit-key" });
      expect(new TextEncoder().encode(overLimit).length).toBe(BODY_LIMIT_BYTES + 1);
      expect(new TextEncoder().encode(atLimit).length).toBe(BODY_LIMIT_BYTES);

      // Without a session the route would answer 401, so a 413 shows the limit runs first.
      const unauthenticated = await app.request(`${BASE_URL}/api/v1/keys`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: overLimit,
      });
      expect(unauthenticated.status).toBe(413);
      expect(await unauthenticated.json()).toEqual({
        error: "Payload Too Large",
      });

      // Declared Content-Length over the limit
      const declared = await app.request(`${BASE_URL}/api/v1/keys`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Content-Length": String(BODY_LIMIT_BYTES + 1),
          Authorization: `Bearer ${bearerToken}`,
        },
        body: overLimit,
      });
      expect(declared.status).toBe(413);

      // Streamed body without Content-Length
      const streamed = await app.request(`${BASE_URL}/api/v1/keys`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: chunkedStream(overLimit),
        duplex: "half",
      } as RequestInit);
      expect(streamed.status).toBe(413);

      // Better Auth routes sit behind the same limit
      const oversizedSignUp = await app.request(`${BASE_URL}/api/auth/sign-up/email`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: paddedJson(BODY_LIMIT_BYTES + 1, {
          name: "Oversized Sign Up",
          email: "oversized@inference.local",
          password: "strong-offline-password-123!",
        }),
      });
      expect(oversizedSignUp.status).toBe(413);

      // A body of exactly the limit reaches the route
      const atLimitUnauthenticated = await app.request(`${BASE_URL}/api/v1/keys`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: atLimit,
      });
      expect(atLimitUnauthenticated.status).toBe(401);
      const atLimitStreamed = await app.request(`${BASE_URL}/api/v1/keys`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          Authorization: `Bearer ${bearerToken}`,
        },
        body: chunkedStream(atLimit),
        duplex: "half",
      } as RequestInit);
      expect(atLimitStreamed.status).toBe(201);
    });
  });
});
