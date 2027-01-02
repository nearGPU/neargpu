import {
  type AppDatabase,
  bootstrapSchema,
  computeProviders,
  deployments,
  eq,
  models,
} from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { type ControlPlaneAuth, createAuth } from "./auth.ts";
import { openDatabase } from "./database-lock.ts";
import { ensureBootstrapInferenceApiKey } from "./keys.ts";
import { hostedSecrets, localSecrets } from "./secrets.ts";

export interface SeedDefaultsOptions {
  awsEmulatorEndpoint?: string;
  defaultS3Uri?: string;
  idleTimeoutSec?: number;
  bootstrapDevApiKey?: string;
}

export async function seedDefaultLocalCatalog(
  db: AppDatabase,
  auth: ControlPlaneAuth,
  opts: SeedDefaultsOptions = {},
) {
  const existingProvider = await db
    .select()
    .from(computeProviders)
    .where(eq(computeProviders.id, "local-aws-emulator"))
    .limit(1);

  if (existingProvider.length === 0) {
    await db.insert(computeProviders).values([
      {
        id: "local-aws-emulator",
        name: "Local AWS Emulator (EC2 + S3)",
        kind: "aws-ec2",
        endpointUrl: opts.awsEmulatorEndpoint ?? "https://127.0.0.1:9297",
        region: "us-east-1",
        enabled: true,
      },
      {
        id: "akash-oss-grid",
        name: "Akash Open-Source GPU Network",
        kind: "akash",
        endpointUrl: "https://console-api.akash.network",
        region: "global",
        enabled: true,
      },
      {
        id: "openstack-sovereign",
        name: "OpenStack Nova/Ironic Bare-Metal GPUs",
        kind: "openstack",
        endpointUrl: "https://compute.openstack.internal/v2.1",
        region: "eu-central-1",
        enabled: true,
      },
      {
        id: "prime-intellect",
        name: "Prime Intellect Decentralized Pods",
        kind: "prime-intellect",
        endpointUrl: "https://api.primeintellect.ai/api/v1",
        region: "global",
        enabled: true,
      },
    ]);
  }

  const existingModel = await db.select().from(models).where(eq(models.id, "qwen-coder")).limit(1);

  if (existingModel.length === 0) {
    await db.insert(models).values({
      id: "qwen-coder",
      displayName: "Qwen3 4B Instruct (Scale-to-Zero Metal/CUDA)",
      hfRepo: "unsloth/Qwen3-4B-Instruct-2507-GGUF",
      s3Uri: opts.defaultS3Uri ?? "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
      format: "gguf",
      engine: "llama-server",
      vramRequiredMb: 3200,
      engineConfig: {
        contextLength: 32768,
        toolCallGrammar: true,
        cacheReuseTokens: 256,
      },
    });
  }

  const existingDeployment = await db
    .select()
    .from(deployments)
    .where(eq(deployments.id, "dep-qwen-coder-local"))
    .limit(1);

  if (existingDeployment.length === 0) {
    await db.insert(deployments).values({
      id: "dep-qwen-coder-local",
      modelId: "qwen-coder",
      providerId: "local-aws-emulator",
      instanceType: "g6e.xlarge",
      minReplicas: 0,
      maxReplicas: 2,
      idleTimeoutSec: opts.idleTimeoutSec ?? Number(process.env.DEFAULT_IDLE_TIMEOUT_SEC ?? 600),
      status: "scaled_to_zero",
    });
  }

  // Optional deterministic dev key bootstrap for local harnesses
  if (opts.bootstrapDevApiKey) {
    const devEmail = "operator@local.inference";
    let userId: string | undefined;
    try {
      const signUpRes = await auth.api.signUpEmail({
        body: {
          name: "Local Operator",
          email: devEmail,
          password: "local-operator-password-123!",
        },
      });
      userId = signUpRes.user?.id;
    } catch {
      const signInRes = await auth.api.signInEmail({
        body: {
          email: devEmail,
          password: "local-operator-password-123!",
        },
      });
      userId = signInRes.user?.id;
    }

    if (userId) {
      await ensureBootstrapInferenceApiKey(
        db,
        {
          userId,
          name: "default-local-harness-key",
          allowedModels: ["*"],
        },
        opts.bootstrapDevApiKey,
      );
    }
  }
}

if (import.meta.main) {
  const port = Number(process.env.CONTROL_PLANE_PORT ?? 3001);
  const hostname = process.env.CONTROL_PLANE_HOST ?? "127.0.0.1";
  const databaseUrl = process.env.DATABASE_URL ?? "../../.data/pglite";
  const seedLocalDefaults = process.env.SEED_LOCAL_DEFAULTS !== "0";
  const secrets = seedLocalDefaults ? localSecrets(process.env) : hostedSecrets(process.env);

  const { db, pglite, kind } = await openDatabase(databaseUrl, { hostname, port });
  await bootstrapSchema(db, pglite);
  const auth = createAuth(db, {
    secret: secrets.auth,
    baseURL: process.env.BETTER_AUTH_URL ?? `http://127.0.0.1:${port}`,
    // The seeded operator's password is in this file, so a closed sign-up would
    // protect nothing here. Local tools and benchmark runs create accounts freely.
    allowSignUp: seedLocalDefaults || undefined,
  });

  if (seedLocalDefaults) {
    await seedDefaultLocalCatalog(db, auth, {
      awsEmulatorEndpoint: process.env.AWS_ENDPOINT_URL ?? "https://127.0.0.1:9297",
      defaultS3Uri:
        process.env.DEFAULT_MODEL_S3_URI ??
        "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
      bootstrapDevApiKey: process.env.BOOTSTRAP_DEV_API_KEY ?? "ngpu_sk_local_dev_harness_key_0001",
    });
  }

  const app = createControlPlaneApp({
    db,
    auth,
    internalSharedSecret: secrets.internal,
    credentialsEncryptionSecret: secrets.credentials,
  });
  const server = Bun.serve({
    port,
    hostname,
    fetch: app.fetch,
  });

  console.log(`[control-plane] listening on http://${server.hostname}:${server.port} (db=${kind})`);
}
