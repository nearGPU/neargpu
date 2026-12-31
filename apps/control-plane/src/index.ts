import { bootstrapSchema, createDatabase } from "@neargpu/db";
import { Hono } from "hono";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";
import { MissingSecretsError, hostedSecrets } from "./secrets.ts";

type ControlPlaneApp = ReturnType<typeof createControlPlaneApp>;

let initializedAppPromise: Promise<ControlPlaneApp> | null = null;

async function initFluidComputeApp(): Promise<ControlPlaneApp> {
  const secrets = hostedSecrets(typeof process !== "undefined" ? process.env : {});
  const databaseUrl =
    (typeof process !== "undefined" ? process.env.DATABASE_URL : undefined) ?? "memory://";
  const { db, pglite } = createDatabase({ databaseUrl });

  if (
    pglite !== null ||
    (typeof process !== "undefined" && process.env.AUTO_BOOTSTRAP_SCHEMA === "1")
  ) {
    await bootstrapSchema(db, pglite);
  }

  const auth = createAuth(db, { secret: secrets.auth });
  return createControlPlaneApp({
    db,
    auth,
    internalSharedSecret: secrets.internal,
    credentialsEncryptionSecret: secrets.credentials,
  });
}

export function resetFluidComputeAppForTests() {
  initializedAppPromise = null;
}

/**
 * Zero-config Hono entrypoint for Vercel Fluid Compute.
 * Reuses the initialized Neon/PGlite Hono pipeline across concurrent Fluid Compute invocations.
 */
const app = new Hono();

app.all("*", async (c) => {
  if (!initializedAppPromise) {
    initializedAppPromise = initFluidComputeApp();
  }
  const target = await initializedAppPromise;
  return target.fetch(c.req.raw);
});

// Only a failed initialization ends here: the app itself answers for errors in its routes.
app.onError((error, c) => {
  if (error instanceof MissingSecretsError) {
    console.error(error.message);
    return c.json({ error: error.message }, 500);
  }
  console.error(error);
  return c.text("Internal Server Error", 500);
});

export default app;
