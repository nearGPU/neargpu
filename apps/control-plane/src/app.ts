import {
  type AppDatabase,
  type EngineKind,
  type ModelEngineConfig,
  adaptationJobs,
  and,
  computeProviders,
  deployments,
  desc,
  eq,
  loraAdapters,
  member,
  models,
  usageEvents,
  workerLeases,
} from "@neargpu/db";
import { Hono } from "hono";
import { bodyLimit } from "hono/body-limit";
import { z } from "zod";
import type { ControlPlaneAuth } from "./auth.ts";
import {
  type ProviderRuntimeCredentials,
  decryptProviderCredentials,
  encryptProviderCredentials,
} from "./crypto.ts";
import {
  issueInferenceApiKey,
  listInferenceApiKeys,
  revokeInferenceApiKey,
  verifyInferenceApiKey,
} from "./keys.ts";

export interface ControlPlaneDeps {
  db: AppDatabase;
  auth: ControlPlaneAuth;
  internalSharedSecret?: string;
  credentialsEncryptionSecret?: string;
}

// Largest accepted request body. Legitimate bodies stay within a few dozen KB
// (a model with an inline chat template, a key listing hundreds of model ids).
const MAX_REQUEST_BODY_BYTES = 256 * 1024;

// Length caps for the request arrays. zod rejects an array over its cap with a
// single issue before it parses any element. Each cap leaves wide headroom:
// - allowedModels lists catalog model ids, and ["*"] already allows them all;
// - llama-server lists 256 options, so 512 args hold every option with a value;
// - the gateway walks fallback providers in order within one 180 s cold start;
// - every LoRA adapter is synced and mounted together on a single engine.
const MAX_KEY_ALLOWED_MODELS = 256;
const MAX_MODEL_EXTRA_ARGS = 512;
const MAX_DEPLOYMENT_FALLBACK_PROVIDERS = 32;
const MAX_DEPLOYMENT_LORA_ADAPTERS = 32;

function validateGangEndpointUrl(rawUrl: string): string | null {
  const withoutScheme = rawUrl.slice("gang://".length);
  if (!withoutScheme || withoutScheme.includes("#")) {
    return "Invalid gang:// endpointUrl";
  }
  const qIdx = withoutScheme.indexOf("?");
  const rawMembers = (qIdx >= 0 ? withoutScheme.slice(0, qIdx) : withoutScheme).replace(/\/+$/, "");
  const rawQuery = qIdx >= 0 ? withoutScheme.slice(qIdx + 1) : undefined;

  if (!rawMembers || rawMembers.includes("/")) {
    return "gang:// endpointUrl must list comma-separated node IDs (e.g. gang://mac-0,mac-1)";
  }

  const parts = rawMembers.split(",");
  if (parts.length < 2) {
    return "gang:// endpointUrl requires at least two distinct member node IDs";
  }
  const seen = new Set<string>();
  for (const part of parts) {
    if (!part || part.trim() !== part || /\s/.test(part)) {
      return `Invalid member node ID '${part}' in gang:// endpointUrl`;
    }
    if (seen.has(part)) {
      return `Duplicate member node ID '${part}' in gang:// endpointUrl`;
    }
    seen.add(part);
  }

  if (rawQuery !== undefined && rawQuery.length > 0) {
    const params = new URLSearchParams(rawQuery);
    for (const key of params.keys()) {
      if (key !== "transport") {
        return `Unsupported query parameter '${key}' in gang:// endpointUrl`;
      }
    }
    const transport = params.get("transport");
    if (
      transport !== null &&
      transport !== "auto" &&
      transport !== "jaccl" &&
      transport !== "ring"
    ) {
      return `Unsupported gang:// transport '${transport}'; expected auto, jaccl, or ring`;
    }
  }

  return null;
}

async function isOrganizationMember(db: AppDatabase, userId: string, organizationId: string) {
  const [membership] = await db
    .select({ id: member.id })
    .from(member)
    .where(and(eq(member.userId, userId), eq(member.organizationId, organizationId)))
    .limit(1);
  return membership !== undefined;
}

const providerCredentialsSchema = z.object({
  apiKey: z.string().min(1).optional(),
  awsAccessKeyId: z.string().min(1).optional(),
  awsSecretAccessKey: z.string().min(1).optional(),
  awsSessionToken: z.string().min(1).optional(),
  s3EndpointUrl: z.string().url().optional(),
  s3Region: z.string().min(1).optional(),
  s3AccessKeyId: z.string().min(1).optional(),
  s3SecretAccessKey: z.string().min(1).optional(),
});

export function createControlPlaneApp(deps: ControlPlaneDeps) {
  const { db, auth } = deps;
  const internalSecret =
    deps.internalSharedSecret ??
    (typeof process !== "undefined" ? process.env.INTERNAL_CONTROL_SECRET : undefined) ??
    "dev-internal-gateway-secret";
  const credentialsSecret =
    deps.credentialsEncryptionSecret ??
    (typeof process !== "undefined"
      ? (process.env.PROVIDER_CREDENTIALS_KEY ?? process.env.BETTER_AUTH_SECRET)
      : undefined) ??
    "dev-only-neargpu-control-secret-min-32-chars!!";

  const app = new Hono();

  // Answers 413 to an oversized body before any route reads it, Better Auth's
  // handler included. A body without Content-Length is counted while streamed.
  app.use(
    "*",
    bodyLimit({
      maxSize: MAX_REQUEST_BODY_BYTES,
      onError: (c) => c.json({ error: "Payload Too Large" }, 413),
    }),
  );

  app.get("/health", (c) => c.json({ status: "ok", service: "neargpu-control-plane" }));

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
      allowedModels: z.array(z.string()).max(MAX_KEY_ALLOWED_MODELS).optional(),
      organizationId: z.string().optional(),
      providerId: z.string().min(1).optional(),
    });
    const parsed = bodySchema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    // Someone else's organization answers like one that doesn't exist.
    const { organizationId } = parsed.data;
    if (
      organizationId !== undefined &&
      !(await isOrganizationMember(db, session.user.id, organizationId))
    ) {
      return c.json({ error: `Unknown organization '${organizationId}'` }, 400);
    }

    if (parsed.data.providerId) {
      const [provRow] = await db
        .select({ id: computeProviders.id })
        .from(computeProviders)
        .where(eq(computeProviders.id, parsed.data.providerId))
        .limit(1);
      if (!provRow) {
        return c.json({ error: `Unknown compute provider '${parsed.data.providerId}'` }, 400);
      }
    }

    const created = await issueInferenceApiKey(db, {
      userId: session.user.id,
      name: parsed.data.name,
      allowedModels: parsed.data.allowedModels,
      organizationId,
      providerId: parsed.data.providerId,
    });
    return c.json(created, 201);
  });

  app.get("/api/v1/keys", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const keys = await listInferenceApiKeys(db, session.user.id);
    return c.json({ keys });
  });

  app.delete("/api/v1/keys/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const keyId = c.req.param("id");
    const revoked = await revokeInferenceApiKey(db, session.user.id, keyId);
    if (!revoked) {
      return c.json({ error: "API key not found" }, 404);
    }
    return c.json({ id: keyId, revoked: true });
  });

  // Public/authenticated catalog endpoints (redacts encryptedCredentials at rest)
  app.get("/api/v1/providers", async (c) => {
    const rows = await db.select().from(computeProviders);
    const redacted = rows.map(({ encryptedCredentials, ...rest }) => ({
      ...rest,
      hasCredentials: Boolean(encryptedCredentials),
    }));
    return c.json({ providers: redacted });
  });

  app.post("/api/v1/providers", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const schema = z
      .object({
        id: z.string().min(1),
        name: z.string().min(1),
        kind: z.enum(["aws-ec2", "akash", "openstack", "prime-intellect", "runpod", "remote-node"]),
        endpointUrl: z.string().min(1).optional(),
        region: z.string().min(1).default("us-east-1"),
        organizationId: z.string().min(1).optional(),
        enabled: z.boolean().default(true),
        credentials: providerCredentialsSchema.optional(),
      })
      .superRefine((val, ctx) => {
        if (!val.endpointUrl) return;
        if (val.endpointUrl.startsWith("gang://")) {
          if (val.kind !== "remote-node") {
            ctx.addIssue({
              code: z.ZodIssueCode.custom,
              path: ["endpointUrl"],
              message: "gang:// endpointUrl is only supported on remote-node providers",
            });
            return;
          }
          const gangErr = validateGangEndpointUrl(val.endpointUrl);
          if (gangErr) {
            ctx.addIssue({
              code: z.ZodIssueCode.custom,
              path: ["endpointUrl"],
              message: gangErr,
            });
          }
          return;
        }
        try {
          new URL(val.endpointUrl);
        } catch {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            path: ["endpointUrl"],
            message: "Invalid url",
          });
        }
      });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    // Someone else's organization answers like one that doesn't exist.
    const { organizationId } = parsed.data;
    if (
      organizationId !== undefined &&
      !(await isOrganizationMember(db, session.user.id, organizationId))
    ) {
      return c.json({ error: `Unknown organization '${organizationId}'` }, 400);
    }

    const encryptedCredentials = parsed.data.credentials
      ? await encryptProviderCredentials(parsed.data.credentials, credentialsSecret)
      : null;

    await db.insert(computeProviders).values({
      id: parsed.data.id,
      organizationId: organizationId ?? null,
      name: parsed.data.name,
      kind: parsed.data.kind,
      endpointUrl: parsed.data.endpointUrl ?? null,
      region: parsed.data.region,
      encryptedCredentials,
      enabled: parsed.data.enabled,
    });

    return c.json(
      {
        id: parsed.data.id,
        hasCredentials: Boolean(encryptedCredentials),
      },
      201,
    );
  });

  app.get("/api/v1/models", async (c) => {
    const rows = await db.select().from(models);
    return c.json({ models: rows });
  });

  const speculativeDecodingSchema = z
    .object({
      mode: z.enum([
        "ngram-mod",
        "ngram-simple",
        "ngram-cache",
        "draft-simple",
        "draft-eagle3",
        "draft-dflash2",
      ]),
      nMin: z.number().int().positive().optional(),
      nMax: z.number().int().positive().optional(),
      nMatch: z.number().int().positive().optional(),
      draftModelS3Uri: z.string().startsWith("s3://").optional(),
      draftSampling: z.enum(["greedy", "probabilistic"]).optional(),
    })
    .superRefine((val, ctx) => {
      if (
        (val.mode === "draft-simple" ||
          val.mode === "draft-eagle3" ||
          val.mode === "draft-dflash2") &&
        !val.draftModelS3Uri
      ) {
        ctx.addIssue({
          code: z.ZodIssueCode.custom,
          path: ["draftModelS3Uri"],
          message: "draftModelS3Uri is required when speculativeDecoding.mode uses a draft model",
        });
      }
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
      engine: z.enum(["llama-server", "mistral-rs", "mlx", "splash"]).default("llama-server"),
      vramRequiredMb: z.number().int().positive().default(4096),
      engineConfig: z
        .object({
          contextLength: z.number().int().positive().default(32768),
          toolCallGrammar: z.boolean().default(true),
          cacheReuseTokens: z.number().int().nonnegative().default(256),
          speculativeDecoding: speculativeDecodingSchema.optional(),
          extraArgs: z.array(z.string()).max(MAX_MODEL_EXTRA_ARGS).optional(),
        })
        .optional(),
    });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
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

  app.patch("/api/v1/models/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const patchSchema = z.object({
      displayName: z.string().min(1).optional(),
      hfRepo: z.string().min(1).optional(),
      s3Uri: z.string().startsWith("s3://").optional(),
      format: z.enum(["gguf", "safetensors"]).optional(),
      engine: z.enum(["llama-server", "mistral-rs", "mlx", "splash"]).optional(),
      vramRequiredMb: z.number().int().positive().optional(),
      engineConfig: z
        .object({
          contextLength: z.number().int().positive().optional(),
          toolCallGrammar: z.boolean().optional(),
          cacheReuseTokens: z.number().int().nonnegative().optional(),
          speculativeDecoding: speculativeDecodingSchema.nullable().optional(),
          extraArgs: z.array(z.string()).max(MAX_MODEL_EXTRA_ARGS).nullable().optional(),
        })
        .optional(),
    });
    const parsed = patchSchema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const modelId = c.req.param("id");
    const [current] = await db.select().from(models).where(eq(models.id, modelId)).limit(1);
    if (!current) {
      return c.json({ error: "Model not found" }, 404);
    }

    const prevCfg = current.engineConfig;
    const patchCfg = parsed.data.engineConfig;
    const nextSpec =
      patchCfg?.speculativeDecoding === undefined
        ? prevCfg.speculativeDecoding
        : (patchCfg.speculativeDecoding ?? undefined);
    const nextExtraArgs =
      patchCfg?.extraArgs === undefined ? prevCfg.extraArgs : (patchCfg.extraArgs ?? undefined);
    const mergedEngineConfig: ModelEngineConfig = {
      contextLength: patchCfg?.contextLength ?? prevCfg.contextLength,
      toolCallGrammar: patchCfg?.toolCallGrammar ?? prevCfg.toolCallGrammar,
      cacheReuseTokens: patchCfg?.cacheReuseTokens ?? prevCfg.cacheReuseTokens,
      ...(nextSpec !== undefined ? { speculativeDecoding: nextSpec } : {}),
      ...(nextExtraArgs !== undefined ? { extraArgs: nextExtraArgs } : {}),
    };

    const [updated] = await db
      .update(models)
      .set({
        ...(parsed.data.displayName !== undefined ? { displayName: parsed.data.displayName } : {}),
        ...(parsed.data.hfRepo !== undefined ? { hfRepo: parsed.data.hfRepo } : {}),
        ...(parsed.data.s3Uri !== undefined ? { s3Uri: parsed.data.s3Uri } : {}),
        ...(parsed.data.format !== undefined ? { format: parsed.data.format } : {}),
        ...(parsed.data.engine !== undefined ? { engine: parsed.data.engine } : {}),
        ...(parsed.data.vramRequiredMb !== undefined
          ? { vramRequiredMb: parsed.data.vramRequiredMb }
          : {}),
        engineConfig: mergedEngineConfig,
      })
      .where(eq(models.id, modelId))
      .returning();

    return c.json({ id: modelId, model: updated });
  });

  app.delete("/api/v1/models/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const modelId = c.req.param("id");
    const [existing] = await db
      .select({ id: models.id })
      .from(models)
      .where(eq(models.id, modelId))
      .limit(1);
    if (!existing) {
      return c.json({ error: "Model not found" }, 404);
    }
    await db.delete(models).where(eq(models.id, modelId));
    return c.json({ id: modelId, deleted: true });
  });

  app.get("/api/v1/adapters", async (c) => {
    const baseModelId = c.req.query("baseModelId") || undefined;
    const rows = baseModelId
      ? await db
          .select()
          .from(loraAdapters)
          .where(eq(loraAdapters.baseModelId, baseModelId))
          .orderBy(desc(loraAdapters.createdAt))
      : await db.select().from(loraAdapters).orderBy(desc(loraAdapters.createdAt));
    return c.json({ adapters: rows });
  });

  app.post("/api/v1/adapters", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const schema = z.object({
      id: z.string().min(1),
      name: z.string().min(1),
      baseModelId: z.string().min(1).optional(),
      s3Uri: z.string().startsWith("s3://"),
      defaultScale: z.number().positive().max(4).default(1.0),
    });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    await db.insert(loraAdapters).values({
      id: parsed.data.id,
      name: parsed.data.name,
      baseModelId: parsed.data.baseModelId ?? null,
      s3Uri: parsed.data.s3Uri,
      defaultScale: parsed.data.defaultScale,
    });
    return c.json({ id: parsed.data.id }, 201);
  });

  app.delete("/api/v1/adapters/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const adapterId = c.req.param("id");
    const existing = await db
      .select()
      .from(loraAdapters)
      .where(eq(loraAdapters.id, adapterId))
      .limit(1);
    if (existing.length === 0) {
      return c.json({ error: "LoRA adapter not found" }, 404);
    }
    await db.delete(loraAdapters).where(eq(loraAdapters.id, adapterId));
    return c.json({ id: adapterId, deleted: true });
  });

  app.get("/api/v1/deployments", async (c) => {
    const rows = await db.select().from(deployments);
    return c.json({ deployments: rows });
  });

  app.post("/api/v1/deployments", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const schema = z.object({
      id: z.string().min(1),
      modelId: z.string().min(1),
      providerId: z.string().min(1),
      fallbackProviderIds: z
        .array(z.string().min(1))
        .max(MAX_DEPLOYMENT_FALLBACK_PROVIDERS)
        .default([]),
      loraAdapters: z
        .array(
          z.object({
            id: z.string().min(1),
            scale: z.number().positive().max(4).optional(),
          }),
        )
        .max(MAX_DEPLOYMENT_LORA_ADAPTERS)
        .default([]),
      instanceType: z.string().min(1).default("g6e.xlarge"),
      minReplicas: z.number().int().nonnegative().default(0),
      maxReplicas: z.number().int().positive().default(2),
      maxConcurrentPerWorker: z.number().int().positive().default(4),
      idleTimeoutSec: z.number().int().positive().default(600),
    });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    if (parsed.data.loraAdapters.length > 0) {
      const allAdapters = await db.select().from(loraAdapters);
      const adapterMap = new Map(allAdapters.map((a) => [a.id, a]));
      for (const binding of parsed.data.loraAdapters) {
        const found = adapterMap.get(binding.id);
        if (!found) {
          return c.json({ error: `Unknown LoRA adapter '${binding.id}'` }, 400);
        }
        if (found.baseModelId && found.baseModelId !== parsed.data.modelId) {
          return c.json(
            {
              error: `LoRA adapter '${binding.id}' targets base model '${found.baseModelId}', not '${parsed.data.modelId}'`,
            },
            400,
          );
        }
      }
    }

    await db.insert(deployments).values({
      id: parsed.data.id,
      modelId: parsed.data.modelId,
      providerId: parsed.data.providerId,
      fallbackProviderIds: parsed.data.fallbackProviderIds,
      loraAdapters: parsed.data.loraAdapters,
      instanceType: parsed.data.instanceType,
      minReplicas: parsed.data.minReplicas,
      maxReplicas: parsed.data.maxReplicas,
      maxConcurrentPerWorker: parsed.data.maxConcurrentPerWorker,
      idleTimeoutSec: parsed.data.idleTimeoutSec,
      status: "scaled_to_zero",
    });

    return c.json({ id: parsed.data.id }, 201);
  });

  app.delete("/api/v1/deployments/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }
    const deploymentId = c.req.param("id");
    const [existing] = await db
      .select({ id: deployments.id })
      .from(deployments)
      .where(eq(deployments.id, deploymentId))
      .limit(1);
    if (!existing) {
      return c.json({ error: "Deployment not found" }, 404);
    }
    await db.delete(deployments).where(eq(deployments.id, deploymentId));
    return c.json({ id: deploymentId, deleted: true });
  });

  app.get("/api/v1/jobs", async (c) => {
    const querySchema = z.object({
      status: z
        .enum(["pending", "running", "completed", "failed", "promoted", "rejected"])
        .optional(),
      baseModelId: z.string().min(1).optional(),
      limit: z.coerce.number().int().min(1).max(500).default(50),
    });
    const parsed = querySchema.safeParse({
      status: c.req.query("status") || undefined,
      baseModelId: c.req.query("baseModelId") || undefined,
      limit: c.req.query("limit") || undefined,
    });
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const conditions = [];
    if (parsed.data.status) {
      conditions.push(eq(adaptationJobs.status, parsed.data.status));
    }
    if (parsed.data.baseModelId) {
      conditions.push(eq(adaptationJobs.baseModelId, parsed.data.baseModelId));
    }

    const baseQuery = db.select().from(adaptationJobs);
    const filteredQuery = conditions.length > 0 ? baseQuery.where(and(...conditions)) : baseQuery;
    const rows = await filteredQuery
      .orderBy(desc(adaptationJobs.createdAt))
      .limit(parsed.data.limit);
    return c.json({ jobs: rows });
  });

  app.post("/api/v1/jobs", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const schema = z
      .object({
        id: z.string().min(1).optional(),
        kind: z.enum(["imatrix-quantize", "finetune"]),
        baseModelId: z.string().min(1).optional(),
        baseS3Uri: z.string().min(1).optional(),
        datasetS3Uri: z.string().min(1),
        outputS3Uri: z.string().startsWith("s3://"),
        targetQuant: z.string().min(1).optional(),
        params: z
          .object({
            chunks: z.number().int().positive().optional(),
            epochs: z.number().int().positive().optional(),
            learningRate: z.number().positive().optional(),
            allowRequantize: z.boolean().optional(),
          })
          .default({}),
      })
      .superRefine((val, ctx) => {
        if (val.kind === "imatrix-quantize" && !val.targetQuant) {
          ctx.addIssue({
            code: z.ZodIssueCode.custom,
            path: ["targetQuant"],
            message: "targetQuant is required for imatrix-quantize jobs",
          });
        }
      });

    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    let resolvedBaseS3Uri = parsed.data.baseS3Uri;
    if (!resolvedBaseS3Uri && parsed.data.baseModelId) {
      const [baseModel] = await db
        .select()
        .from(models)
        .where(eq(models.id, parsed.data.baseModelId))
        .limit(1);
      if (!baseModel) {
        return c.json({ error: `Unknown baseModelId '${parsed.data.baseModelId}'` }, 400);
      }
      resolvedBaseS3Uri = baseModel.s3Uri;
    }

    if (!resolvedBaseS3Uri) {
      return c.json({ error: "Provide either baseS3Uri or a valid registered baseModelId" }, 400);
    }

    const jobId = parsed.data.id ?? crypto.randomUUID();
    const now = new Date();
    const [created] = await db
      .insert(adaptationJobs)
      .values({
        id: jobId,
        kind: parsed.data.kind,
        baseModelId: parsed.data.baseModelId ?? null,
        baseS3Uri: resolvedBaseS3Uri,
        datasetS3Uri: parsed.data.datasetS3Uri,
        outputS3Uri: parsed.data.outputS3Uri,
        targetQuant: parsed.data.targetQuant ?? null,
        params: parsed.data.params,
        status: "pending",
        createdAt: now,
        updatedAt: now,
      })
      .returning();

    return c.json({ id: jobId, job: created }, 201);
  });

  app.patch("/api/v1/jobs/:id", async (c) => {
    const session = await auth.api.getSession({ headers: c.req.raw.headers });
    if (!session?.user) {
      return c.json({ error: "Unauthorized" }, 401);
    }

    const jobId = c.req.param("id");
    const schema = z.object({
      status: z
        .enum(["pending", "running", "completed", "failed", "promoted", "rejected"])
        .optional(),
      baselineScorePct: z.number().min(0).max(100).nullable().optional(),
      candidateScorePct: z.number().min(0).max(100).nullable().optional(),
      errorMessage: z.string().nullable().optional(),
    });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const [existing] = await db
      .select()
      .from(adaptationJobs)
      .where(eq(adaptationJobs.id, jobId))
      .limit(1);
    if (!existing) {
      return c.json({ error: "Adaptation job not found" }, 404);
    }

    const [updated] = await db
      .update(adaptationJobs)
      .set({
        ...(parsed.data.status !== undefined ? { status: parsed.data.status } : {}),
        ...(parsed.data.baselineScorePct !== undefined
          ? { baselineScorePct: parsed.data.baselineScorePct }
          : {}),
        ...(parsed.data.candidateScorePct !== undefined
          ? { candidateScorePct: parsed.data.candidateScorePct }
          : {}),
        ...(parsed.data.errorMessage !== undefined
          ? { errorMessage: parsed.data.errorMessage }
          : {}),
        updatedAt: new Date(),
      })
      .where(eq(adaptationJobs.id, jobId))
      .returning();

    return c.json({ job: updated });
  });

  app.get("/api/v1/usage", async (c) => {
    const querySchema = z.object({
      apiKeyId: z.string().min(1).optional(),
      modelId: z.string().min(1).optional(),
      providerId: z.string().min(1).optional(),
      engine: z.string().min(1).optional(),
      limit: z.coerce.number().int().min(1).max(1000).default(50),
    });
    const parsed = querySchema.safeParse({
      apiKeyId: c.req.query("apiKeyId") || undefined,
      modelId: c.req.query("modelId") || undefined,
      providerId: c.req.query("providerId") || undefined,
      engine: c.req.query("engine") || undefined,
      limit: c.req.query("limit") || undefined,
    });
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const conditions = [];
    if (parsed.data.apiKeyId) {
      conditions.push(eq(usageEvents.apiKeyId, parsed.data.apiKeyId));
    }
    if (parsed.data.modelId) {
      conditions.push(eq(usageEvents.modelId, parsed.data.modelId));
    }
    if (parsed.data.providerId) {
      conditions.push(eq(usageEvents.providerId, parsed.data.providerId));
    }
    if (parsed.data.engine) {
      conditions.push(eq(usageEvents.engine, parsed.data.engine as EngineKind));
    }

    const baseQuery = db.select().from(usageEvents);
    const filteredQuery = conditions.length > 0 ? baseQuery.where(and(...conditions)) : baseQuery;
    const rows = await filteredQuery.orderBy(desc(usageEvents.createdAt)).limit(parsed.data.limit);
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
        providerId: null,
      });
    }

    return c.json({ valid: false }, 200);
  });

  async function decryptProviderRecord(providerRow: typeof computeProviders.$inferSelect) {
    let decryptedCredentials: ProviderRuntimeCredentials | null = null;
    if (providerRow.encryptedCredentials) {
      decryptedCredentials = await decryptProviderCredentials(
        providerRow.encryptedCredentials,
        credentialsSecret,
      );
    }
    const { encryptedCredentials: _redacted, ...providerPublic } = providerRow;
    return {
      ...providerPublic,
      credentials: decryptedCredentials,
      s3EndpointUrl: decryptedCredentials?.s3EndpointUrl ?? null,
    };
  }

  type DecryptedProviderRecord = Awaited<ReturnType<typeof decryptProviderRecord>>;

  function mergeSiblingS3Credentials(
    target: DecryptedProviderRecord,
    siblings: DecryptedProviderRecord[],
  ): DecryptedProviderRecord {
    const donor = siblings.find(
      (p) =>
        Boolean(p.s3EndpointUrl) ||
        Boolean(p.credentials?.s3EndpointUrl) ||
        Boolean(p.credentials?.s3AccessKeyId) ||
        (p.kind === "aws-ec2" && Boolean(p.endpointUrl)),
    );
    if (!donor) {
      return target;
    }

    const ownEndpoint =
      target.s3EndpointUrl ??
      target.credentials?.s3EndpointUrl ??
      (target.kind === "aws-ec2" ? target.endpointUrl : null);
    const donorEndpoint =
      donor.s3EndpointUrl ??
      donor.credentials?.s3EndpointUrl ??
      (donor.kind === "aws-ec2" ? donor.endpointUrl : null) ??
      null;

    const ownRegion =
      target.credentials?.s3Region ?? (target.kind !== "remote-node" ? target.region : undefined);
    const donorRegion =
      donor.credentials?.s3Region ?? (donor.kind !== "remote-node" ? donor.region : undefined);

    const mergedS3EndpointUrl = target.s3EndpointUrl ?? (!ownEndpoint ? donorEndpoint : null);
    const mergedCreds: ProviderRuntimeCredentials = {
      ...target.credentials,
      ...(!ownEndpoint && donorEndpoint ? { s3EndpointUrl: donorEndpoint } : {}),
      ...(!ownRegion && donorRegion ? { s3Region: donorRegion } : {}),
      ...(!target.credentials?.s3AccessKeyId && donor.credentials?.s3AccessKeyId
        ? { s3AccessKeyId: donor.credentials.s3AccessKeyId }
        : {}),
      ...(!target.credentials?.s3SecretAccessKey && donor.credentials?.s3SecretAccessKey
        ? { s3SecretAccessKey: donor.credentials.s3SecretAccessKey }
        : {}),
    };

    const hasMergedCreds = Object.keys(mergedCreds).length > 0;
    return {
      ...target,
      s3EndpointUrl: mergedS3EndpointUrl,
      credentials: hasMergedCreds ? mergedCreds : null,
    };
  }

  // Resolve full deployment + model + primary & fallback providers (including decrypted runtime credentials) for the Rust Gateway
  app.get("/internal/deployments/:modelId", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const modelId = c.req.param("modelId");
    const targetProviderId = c.req.query("providerId")?.trim() || undefined;

    const depRows = await db.select().from(deployments).where(eq(deployments.modelId, modelId));
    if (depRows.length === 0) {
      return c.json({ error: `No deployment configured for model ${modelId}` }, 404);
    }
    depRows.sort((a, b) => {
      const dt = a.createdAt.getTime() - b.createdAt.getTime();
      return dt !== 0 ? dt : a.id.localeCompare(b.id);
    });

    const dep = targetProviderId
      ? (depRows.find((d) => d.providerId === targetProviderId) ??
        depRows.find((d) => (d.fallbackProviderIds ?? []).includes(targetProviderId)))
      : depRows[0];

    if (!dep) {
      return c.json(
        {
          error: `No deployment configured for model '${modelId}' on provider '${targetProviderId}'`,
        },
        404,
      );
    }

    const [model] = await db.select().from(models).where(eq(models.id, dep.modelId)).limit(1);
    const allProviderRows = await db.select().from(computeProviders);
    const providerMap = new Map(allProviderRows.map((p) => [p.id, p]));

    if (!model) {
      return c.json({ error: "Incomplete deployment topology" }, 500);
    }

    if (targetProviderId) {
      const targetRow = providerMap.get(targetProviderId);
      if (!targetRow || !targetRow.enabled) {
        return c.json(
          {
            error: `Provider '${targetProviderId}' is not available for model '${modelId}'`,
          },
          404,
        );
      }
    }

    const providerRow = providerMap.get(targetProviderId ?? dep.providerId);
    if (!providerRow) {
      return c.json({ error: "Incomplete deployment topology" }, 500);
    }

    try {
      let primaryProvider = await decryptProviderRecord(providerRow);
      const fallbackProviders: DecryptedProviderRecord[] = [];

      if (targetProviderId) {
        const siblingIds = [dep.providerId, ...(dep.fallbackProviderIds ?? [])].filter(
          (id) => id !== targetProviderId,
        );
        const decryptedSiblings: DecryptedProviderRecord[] = [];
        for (const sibId of siblingIds) {
          const sibRow = providerMap.get(sibId);
          if (sibRow && sibRow.enabled) {
            decryptedSiblings.push(await decryptProviderRecord(sibRow));
          }
        }
        primaryProvider = mergeSiblingS3Credentials(primaryProvider, decryptedSiblings);
      } else {
        for (const fbId of dep.fallbackProviderIds ?? []) {
          const fbRow = providerMap.get(fbId);
          if (fbRow && fbRow.enabled) {
            fallbackProviders.push(await decryptProviderRecord(fbRow));
          }
        }
      }

      const resolvedLoraAdapters: Array<{
        id: string;
        s3Uri: string;
        scale: number;
      }> = [];
      const bindings = dep.loraAdapters ?? [];
      if (bindings.length > 0) {
        const adapterRows = await db.select().from(loraAdapters);
        const adapterMap = new Map(adapterRows.map((a) => [a.id, a]));
        for (const binding of bindings) {
          const adapterRow = adapterMap.get(binding.id);
          if (adapterRow) {
            resolvedLoraAdapters.push({
              id: adapterRow.id,
              s3Uri: adapterRow.s3Uri,
              scale: binding.scale ?? adapterRow.defaultScale,
            });
          }
        }
      }

      return c.json({
        deployment: dep,
        model,
        provider: primaryProvider,
        fallbackProviders,
        loraAdapters: resolvedLoraAdapters,
      });
    } catch {
      return c.json({ error: "Failed decrypting provider credentials" }, 500);
    }
  });

  app.get("/internal/leases", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const leaseRows = await db.select().from(workerLeases).orderBy(desc(workerLeases.updatedAt));
    const allProviderRows = await db.select().from(computeProviders);
    const providerMap = new Map(allProviderRows.map((p) => [p.id, p]));

    const resolvedLeases = [];
    for (const row of leaseRows) {
      const provRow = providerMap.get(row.providerId);
      let resolvedProv = null;
      if (provRow) {
        try {
          resolvedProv = await decryptProviderRecord(provRow);
        } catch {
          resolvedProv = null;
        }
      }
      resolvedLeases.push({
        ...row,
        provider: resolvedProv,
      });
    }
    return c.json({ leases: resolvedLeases });
  });

  app.post("/internal/leases", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const schema = z.object({
      workerId: z.string().min(1),
      deploymentId: z.string().min(1).optional(),
      modelId: z.string().min(1),
      providerId: z.string().min(1),
      providerInstanceId: z.string().min(1),
      inferenceBaseUrl: z.string().min(1),
      engine: z.enum(["llama-server", "mistral-rs", "mlx", "splash"]).optional(),
      idleTimeoutSec: z.number().int().positive().default(600),
    });
    const parsed = schema.safeParse(await c.req.json().catch(() => ({})));
    if (!parsed.success) {
      return c.json({ error: parsed.error.flatten() }, 400);
    }

    const now = new Date();
    await db
      .insert(workerLeases)
      .values({
        workerId: parsed.data.workerId,
        deploymentId: parsed.data.deploymentId ?? null,
        modelId: parsed.data.modelId,
        providerId: parsed.data.providerId,
        providerInstanceId: parsed.data.providerInstanceId,
        inferenceBaseUrl: parsed.data.inferenceBaseUrl,
        engine: parsed.data.engine ?? null,
        idleTimeoutSec: parsed.data.idleTimeoutSec,
        updatedAt: now,
      })
      .onConflictDoUpdate({
        target: workerLeases.workerId,
        set: {
          deploymentId: parsed.data.deploymentId ?? null,
          modelId: parsed.data.modelId,
          providerId: parsed.data.providerId,
          providerInstanceId: parsed.data.providerInstanceId,
          inferenceBaseUrl: parsed.data.inferenceBaseUrl,
          engine: parsed.data.engine ?? null,
          idleTimeoutSec: parsed.data.idleTimeoutSec,
          updatedAt: now,
        },
      });

    return c.json({ workerId: parsed.data.workerId }, 201);
  });

  app.delete("/internal/leases/:workerId", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const workerId = c.req.param("workerId");
    await db.delete(workerLeases).where(eq(workerLeases.workerId, workerId));
    return c.json({ workerId, deleted: true });
  });

  app.post("/internal/usage", async (c) => {
    if (c.req.header("x-internal-secret") !== internalSecret) {
      return c.json({ error: "Forbidden" }, 403);
    }
    const payload = await c.req.json<{
      apiKeyId?: string;
      deploymentId?: string;
      modelId: string;
      providerId?: string | null;
      workerId?: string;
      engine?: EngineKind | null;
      engineVersion?: string | null;
      promptTokens?: number;
      completionTokens?: number;
      cachedTokens?: number;
      promptTokPerSec?: number;
      generationTokPerSec?: number;
      ttftMs?: number;
      coldStartMs?: number;
      totalLatencyMs?: number;
    }>();

    const id = crypto.randomUUID();
    await db.insert(usageEvents).values({
      id,
      apiKeyId: payload.apiKeyId ?? null,
      deploymentId: payload.deploymentId ?? null,
      modelId: payload.modelId,
      providerId: payload.providerId ?? null,
      workerId: payload.workerId ?? null,
      engine: payload.engine ?? null,
      engineVersion: payload.engineVersion ?? null,
      promptTokens: payload.promptTokens ?? 0,
      completionTokens: payload.completionTokens ?? 0,
      cachedTokens: payload.cachedTokens ?? 0,
      promptTokPerSec: payload.promptTokPerSec ?? 0,
      generationTokPerSec: payload.generationTokPerSec ?? 0,
      ttftMs: payload.ttftMs ?? 0,
      coldStartMs: payload.coldStartMs ?? 0,
      totalLatencyMs: payload.totalLatencyMs ?? 0,
    });
    return c.json({ id }, 201);
  });

  return app;
}
