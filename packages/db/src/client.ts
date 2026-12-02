import { PGlite } from "@electric-sql/pglite";
import { neon } from "@neondatabase/serverless";
import { drizzle as drizzleNeon } from "drizzle-orm/neon-http";
import { drizzle as drizzlePglite } from "drizzle-orm/pglite";
import * as schema from "./schema.ts";

export type DatabaseAdapterKind = "pglite" | "neon";

export interface CreateDbOptions {
  /**
   * When starting with `postgres://` or `postgresql://`, uses Neon Serverless HTTP driver
   * (compatible with Vercel Fluid Compute, Cloudflare Workers, and AWS).
   * Otherwise treats the string as a local PGlite data directory or `"memory://"` for 100% offline Postgres.
   */
  databaseUrl?: string;
}

export function createDatabase(options: CreateDbOptions = {}) {
  const envUrl =
    typeof process !== "undefined" ? process.env.DATABASE_URL : undefined;
  const url = options.databaseUrl ?? envUrl ?? "memory://";

  if (url.startsWith("postgres://") || url.startsWith("postgresql://")) {
    const sql = neon(url);
    const db = drizzleNeon({ client: sql, schema });
    return {
      kind: "neon" as const,
      db,
      pglite: null,
      close: async () => {},
    };
  }

  const client = url === "memory://" ? new PGlite() : new PGlite(url);
  const db = drizzlePglite({ client, schema });
  return {
    kind: "pglite" as const,
    db,
    pglite: client,
    close: async () => {
      await client.close();
    },
  };
}

export type AppDatabase = ReturnType<typeof createDatabase>["db"];
