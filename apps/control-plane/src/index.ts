import { bootstrapSchema, createDatabase } from "@neargpu/db";
import { Hono } from "hono";
import { createControlPlaneApp } from "./app.ts";
import { createAuth } from "./auth.ts";

let initializedAppPromise: Promise<Hono> | null = null;

async function initFluidComputeApp(): Promise<Hono> {
  const databaseUrl =
    (typeof process !== "undefined" ? process.env.DATABASE_URL : undefined) ??
    "memory://";
  const { db, pglite } = createDatabase({ databaseUrl });

  if (
    pglite !== null ||
    (typeof process !== "undefined" &&
      process.env.AUTO_BOOTSTRAP_SCHEMA === "1")
  ) {
    await bootstrapSchema(db, pglite);
  }

  const auth = createAuth(db);
  return createControlPlaneApp({ db, auth });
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

export default app;
