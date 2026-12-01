import {
  type AppDatabase,
  computeProviders,
  deployments,
  desc,
  eq,
  models,
  usageEvents,
} from "@neargpu/db";
import { Hono } from "hono";
import { z } from "zod";
import type { ControlPlaneAuth } from "./auth.ts";
import { issueInferenceApiKey, verifyInferenceApiKey } from "./keys.ts";

export interface ControlPlaneDeps {
  db: AppDatabase;
  auth: ControlPlaneAuth;
  internalSharedSecret?: string;
}

export function createControlPlaneApp(deps: ControlPlaneDeps) {
  const { db, auth } = deps;
  const internalSecret =
    deps.internalSharedSecret ??
    process.env.INTERNAL_CONTROL_SECRET ??
    "dev-internal-gateway-secret";

  const app = new Hono();

  app.get("/health", (c) =>
    c.json({ status: "ok", service: "neargpu-control-plane" }),
  );

  // Mount Better Auth handler (supports Bun, Vercel Fluid Compute, Cloudflare Workers, AWS)
  app.on(["GET", "POST"], "/api/auth/*", (c) => auth.handler(c.req.raw));

  // Issue a scoped `ngpu_sk_...` API key for coding harnesses (requires authenticated Better Auth session)
  app.post("/api/v1/keys", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const bodySchema = z.object({
      name: z.string().min(1).default("harness-key"),
      allowedModels: z.array(z.string()).optional(),
      organizationId: z.string().optional(),
    });
    const parsed = bodySchema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const created = await issueInferenceApiKey(db, {
      userId: session.user.id,
      name: parsed.data.name,
      allowedModels: parsed.data.allowedModels,
      organizationId: parsed.data.organizationId,
    });
    return c.json(created, 201);
  });

  // Public/authenticated catalog endpoints
  app.get("/api/v1/providers", async (c) => {
    const rows = await db.select().from(computeProviders);
    return c.json({ providers: rows });
  });

  app.get("/api/v1/models", async (c) => {
    const rows = await db.select().from(models);
    return c.json({ models: rows });
  });

  app.post("/api/v1/models", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const schema = z.object({
      id: z.string().min(1),
      displayName: z.string().min(1),
      hfRepo: z.string().min(1),
      s3Uri: z.string().startsWith("s3://"),
      format: z.enum(["gguf", "safetensors"]).default("gguf"),
      engine: z.enum(["llama-server", "mistral-rs"]).default("llama-server"),
      vramRequiredMb: z.number().int().positive().default(4096),
      engineConfig: z
        .object({
          contextLength: z.number().int().positive().default(32768),
          toolCallGrammar: z.boolean().default(true),
          cacheReuseTokens: z.number().int().nonnegative().default(256),
          extraArgs: z.array(z.string()).optional(),
        })
        .optional(),
    });
    const parsed = schema.safeParse(await c.req.json());
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }
    await db.insert(models).values({
      ...parsed.data,
      engineConfig: parsed.data.engineConfig ?? {
        contextLength: 32768,
        toolCallGrammar: true,
        cacheReuseTokens: 256,
      },
    });
    return c.json({ id: parsed.data.id }, 201);
  });

  app.get("/api/v1/deployments", async (c) => {
    const rows = await db.select().from(deployments);
    return c.json({ deployments: rows });
  });

  app.get("/api/v1/usage", async (c) => {
    const rows = await db
      .select()
      .from(usageEvents)
      .orderBy(desc(usageEvents.createdAt))
      .limit(50);
    return c.json({ usage: rows });
  });

  // ==========================================================================
  // Internal Gateway Endpoints (Protected by x-internal-secret)
  // ==========================================================================

  app.post("/internal/verify-key", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const { token } = await c.req.json<{ token?: string }>();
    if (!token) {
      return c.json({ valid: false }, 200);
    }

    // 1. Check scoped `ngpu_sk_...` inference API key
    if (token.startsWith("ngpu_sk_")) {
      const verified = await verifyInferenceApiKey(db, token);
      return c.json(verified, 200);
    }

    // 2. Fallback: verify Better Auth Bearer session token
    const headers = new Headers({ Authorization: `Bearer ${token}` });
    const session = await auth.api.getSession({ headers });
    if (session?.user) {
      return c.json({
        valid: true,
        keyId: `session:${session.session.id}`,
        userId: session.user.id,
        allowedModels: ["*"],
      });
    }

    return c.json({ valid: false }, 200);
  });

  // Resolve full deployment + model + provider spec for the Rust Gateway cold-start coordinator
  app.get("/internal/deployments/:modelId", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const modelId = c.req.param("modelId");
    const depRows = await db
      .select()
      .from(deployments)
      .where(eq(deployments.modelId, modelId))
      .limit(1);
    const dep = depRows[0];
    if (!dep) {
      return c.json({ error: `No deployment configured for model ${modelId}` }, 404);
    }

    const [model] = await db
      .select()
      .from(models)
      .where(eq(models.id, dep.modelId))
      .limit(1);
    const [provider] = await db
      .select()
      .from(computeProviders)
      .where(eq(computeProviders.id, dep.providerId))
      .limit(1);

    if (!model || !provider) {
      return c.json({ error: "Incomplete deployment topology" }, 500);
    }

    return c.json({
      deployment: dep,
      model,
      provider,
    });
  });

  app.post("/internal/usage", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const payload = await c.req.json<{
      apiKeyId?: string;
      deploymentId?: string;
      modelId: string;
      workerId?: string;
      promptTokens?: number;
      completionTokens?: number;
      coldStartMs?: number;
      totalLatencyMs?: number;
    }>();

    const id = crypto.randomUUID();
    await db.insert(usageEvents).values({
      id,
      apiKeyId: payload.apiKeyId ?? null,
      deploymentId: payload.deploymentId ?? null,
      modelId: payload.modelId,
      workerId: payload.workerId ?? null,
      promptTokens: payload.promptTokens ?? 0,
      completionTokens: payload.completionTokens ?? 0,
      coldStartMs: payload.coldStartMs ?? 0,
      totalLatencyMs: payload.totalLatencyMs ?? 0,
    });
    return c.json({ id }, 201);
  });

  return app;
}
