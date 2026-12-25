import { type AppDatabase, bootstrapSchema, createDatabase } from "@neargpu/db";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";

export interface ControlPlaneWorkerEnv {
  DATABASE_URL: string;
  BETTER_AUTH_SECRET: string;
  BETTER_AUTH_URL?: string;
  INTERNAL_CONTROL_SECRET: string;
  PROVIDER_CREDENTIALS_KEY?: string;
  AUTO_BOOTSTRAP_SCHEMA?: string;
  ALLOW_SIGN_UP?: string;
}

interface CachedLocalStore {
  db: AppDatabase;
  bootstrapped: boolean;
}

const localPgliteStores = new Map<string, Promise<CachedLocalStore>>();

async function resolveWorkerDatabase(env: ControlPlaneWorkerEnv): Promise<{ db: AppDatabase }> {
  const url = env.DATABASE_URL;
  if (url.startsWith("postgres://") || url.startsWith("postgresql://")) {
    // Neon HTTP driver is stateless and safe to instantiate per Cloudflare Worker request
    const { db } = createDatabase({ databaseUrl: url });
    if (env.AUTO_BOOTSTRAP_SCHEMA === "1") {
      await bootstrapSchema(db, null);
    }
    return { db };
  }

  let existing = localPgliteStores.get(url);
  if (!existing) {
    existing = (async () => {
      const { db, pglite } = createDatabase({ databaseUrl: url });
      await bootstrapSchema(db, pglite);
      return { db, bootstrapped: true };
    })();
    localPgliteStores.set(url, existing);
  }
  const store = await existing;
  return { db: store.db };
}

/**
 * Cloudflare Workers Fetch handler resolving all secrets and database connections
 * strictly from per-request Worker `env` bindings without touching `process.env`.
 */
export default {
  async fetch(request: Request, env: ControlPlaneWorkerEnv): Promise<Response> {
    const { db } = await resolveWorkerDatabase(env);
    const baseURL = env.BETTER_AUTH_URL ?? new URL(request.url).origin;
    const auth = createAuth(db, {
      baseURL,
      secret: env.BETTER_AUTH_SECRET,
      allowSignUp: env.ALLOW_SIGN_UP === "1",
    });
    const app = createControlPlaneApp({
      db,
      auth,
      internalSharedSecret: env.INTERNAL_CONTROL_SECRET,
      credentialsEncryptionSecret: env.PROVIDER_CREDENTIALS_KEY ?? env.BETTER_AUTH_SECRET,
    });
    return app.fetch(request);
  },
};
