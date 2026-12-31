import type { PGlite } from "@electric-sql/pglite";
import { sql } from "drizzle-orm";
import type { AppDatabase } from "./client.ts";

const BOOTSTRAP_DDL = `
CREATE TABLE IF NOT EXISTS "user" (
  "id" text PRIMARY KEY NOT NULL,
  "name" text NOT NULL,
  "email" text NOT NULL UNIQUE,
  "email_verified" boolean NOT NULL DEFAULT false,
  "image" text,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "session" (
  "id" text PRIMARY KEY NOT NULL,
  "expires_at" timestamp NOT NULL,
  "token" text NOT NULL UNIQUE,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now(),
  "ip_address" text,
  "user_agent" text,
  "user_id" text NOT NULL REFERENCES "user"("id") ON DELETE CASCADE,
  "active_organization_id" text
);

CREATE TABLE IF NOT EXISTS "account" (
  "id" text PRIMARY KEY NOT NULL,
  "account_id" text NOT NULL,
  "provider_id" text NOT NULL,
  "user_id" text NOT NULL REFERENCES "user"("id") ON DELETE CASCADE,
  "access_token" text,
  "refresh_token" text,
  "id_token" text,
  "access_token_expires_at" timestamp,
  "refresh_token_expires_at" timestamp,
  "scope" text,
  "password" text,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "verification" (
  "id" text PRIMARY KEY NOT NULL,
  "identifier" text NOT NULL,
  "value" text NOT NULL,
  "expires_at" timestamp NOT NULL,
  "created_at" timestamp DEFAULT now(),
  "updated_at" timestamp DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "organization" (
  "id" text PRIMARY KEY NOT NULL,
  "name" text NOT NULL,
  "slug" text UNIQUE,
  "logo" text,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "metadata" text
);

CREATE TABLE IF NOT EXISTS "member" (
  "id" text PRIMARY KEY NOT NULL,
  "organization_id" text NOT NULL REFERENCES "organization"("id") ON DELETE CASCADE,
  "user_id" text NOT NULL REFERENCES "user"("id") ON DELETE CASCADE,
  "role" text NOT NULL DEFAULT 'member',
  "created_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "invitation" (
  "id" text PRIMARY KEY NOT NULL,
  "organization_id" text NOT NULL REFERENCES "organization"("id") ON DELETE CASCADE,
  "email" text NOT NULL,
  "role" text,
  "status" text NOT NULL DEFAULT 'pending',
  "expires_at" timestamp NOT NULL,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "inviter_id" text NOT NULL REFERENCES "user"("id") ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS "device_code" (
  "id" text PRIMARY KEY NOT NULL,
  "device_code" text NOT NULL,
  "user_code" text NOT NULL,
  "user_id" text,
  "expires_at" timestamp NOT NULL,
  "status" text NOT NULL,
  "last_polled_at" timestamp,
  "polling_interval" integer,
  "client_id" text,
  "scope" text
);

CREATE TABLE IF NOT EXISTS "apikey" (
  "id" text PRIMARY KEY NOT NULL,
  "name" text,
  "start" text,
  "prefix" text,
  "key" text NOT NULL,
  "user_id" text NOT NULL REFERENCES "user"("id") ON DELETE CASCADE,
  "refill_interval" integer,
  "refill_amount" integer,
  "last_refill_at" timestamp,
  "enabled" boolean DEFAULT true,
  "rate_limit_enabled" boolean DEFAULT true,
  "rate_limit_time_window" integer,
  "rate_limit_max" integer,
  "request_count" integer DEFAULT 0,
  "remaining" integer,
  "last_request" timestamp,
  "expires_at" timestamp,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now(),
  "permissions" text,
  "metadata" text
);

CREATE TABLE IF NOT EXISTS "compute_providers" (
  "id" text PRIMARY KEY NOT NULL,
  "organization_id" text REFERENCES "organization"("id") ON DELETE CASCADE,
  "name" text NOT NULL,
  "kind" text NOT NULL,
  "endpoint_url" text,
  "region" text NOT NULL DEFAULT 'us-east-1',
  "encrypted_credentials" text,
  "enabled" boolean NOT NULL DEFAULT true,
  "created_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "models" (
  "id" text PRIMARY KEY NOT NULL,
  "display_name" text NOT NULL,
  "hf_repo" text NOT NULL,
  "s3_uri" text NOT NULL,
  "format" text NOT NULL DEFAULT 'gguf',
  "engine" text NOT NULL DEFAULT 'llama-server',
  "vram_required_mb" integer NOT NULL DEFAULT 4096,
  "engine_config" jsonb NOT NULL DEFAULT '{"contextLength":32768,"toolCallGrammar":true,"cacheReuseTokens":256}'::jsonb,
  "created_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "lora_adapters" (
  "id" text PRIMARY KEY NOT NULL,
  "name" text NOT NULL,
  "base_model_id" text REFERENCES "models"("id") ON DELETE SET NULL,
  "s3_uri" text NOT NULL,
  "default_scale" double precision NOT NULL DEFAULT 1.0,
  "created_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "deployments" (
  "id" text PRIMARY KEY NOT NULL,
  "model_id" text NOT NULL REFERENCES "models"("id") ON DELETE CASCADE,
  "provider_id" text NOT NULL REFERENCES "compute_providers"("id") ON DELETE RESTRICT,
  "fallback_provider_ids" jsonb NOT NULL DEFAULT '[]'::jsonb,
  "lora_adapters" jsonb NOT NULL DEFAULT '[]'::jsonb,
  "instance_type" text NOT NULL DEFAULT 'g6e.xlarge',
  "fallback_instance_types" jsonb NOT NULL DEFAULT '[]'::jsonb,
  "min_replicas" integer NOT NULL DEFAULT 0,
  "max_replicas" integer NOT NULL DEFAULT 2,
  "max_concurrent_per_worker" integer NOT NULL DEFAULT 4,
  "idle_timeout_sec" integer NOT NULL DEFAULT 600,
  "status" text NOT NULL DEFAULT 'scaled_to_zero',
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now()
);

ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "fallback_provider_ids" jsonb NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "max_concurrent_per_worker" integer NOT NULL DEFAULT 4;
ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "lora_adapters" jsonb NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE "deployments" ADD COLUMN IF NOT EXISTS "fallback_instance_types" jsonb NOT NULL DEFAULT '[]'::jsonb;

CREATE TABLE IF NOT EXISTS "adaptation_jobs" (
  "id" text PRIMARY KEY NOT NULL,
  "kind" text NOT NULL,
  "base_model_id" text REFERENCES "models"("id") ON DELETE SET NULL,
  "base_s3_uri" text NOT NULL,
  "dataset_s3_uri" text NOT NULL,
  "output_s3_uri" text NOT NULL,
  "target_quant" text,
  "params" jsonb NOT NULL DEFAULT '{}'::jsonb,
  "status" text NOT NULL DEFAULT 'pending',
  "baseline_score_pct" double precision,
  "candidate_score_pct" double precision,
  "error_message" text,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS "worker_leases" (
  "worker_id" text PRIMARY KEY NOT NULL,
  "deployment_id" text REFERENCES "deployments"("id") ON DELETE SET NULL,
  "model_id" text NOT NULL,
  "provider_id" text NOT NULL,
  "provider_instance_id" text NOT NULL,
  "inference_base_url" text NOT NULL,
  "join_token_hash" text,
  "engine" text,
  "idle_timeout_sec" integer NOT NULL DEFAULT 600,
  "created_at" timestamp NOT NULL DEFAULT now(),
  "updated_at" timestamp NOT NULL DEFAULT now()
);

ALTER TABLE "worker_leases" ADD COLUMN IF NOT EXISTS "engine" text;
ALTER TABLE "worker_leases" ADD COLUMN IF NOT EXISTS "join_token_hash" text;

CREATE TABLE IF NOT EXISTS "usage_events" (
  "id" text PRIMARY KEY NOT NULL,
  "api_key_id" text,
  "deployment_id" text REFERENCES "deployments"("id") ON DELETE SET NULL,
  "model_id" text NOT NULL,
  "provider_id" text,
  "worker_id" text,
  "engine" text,
  "engine_version" text,
  "prompt_tokens" integer NOT NULL DEFAULT 0,
  "completion_tokens" integer NOT NULL DEFAULT 0,
  "cached_tokens" integer NOT NULL DEFAULT 0,
  "prompt_tok_per_sec" double precision NOT NULL DEFAULT 0,
  "generation_tok_per_sec" double precision NOT NULL DEFAULT 0,
  "ttft_ms" integer NOT NULL DEFAULT 0,
  "cold_start_ms" integer NOT NULL DEFAULT 0,
  "total_latency_ms" integer NOT NULL DEFAULT 0,
  "created_at" timestamp NOT NULL DEFAULT now()
);

ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "ttft_ms" integer NOT NULL DEFAULT 0;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "provider_id" text;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "engine" text;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "engine_version" text;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "cached_tokens" integer NOT NULL DEFAULT 0;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "prompt_tok_per_sec" double precision NOT NULL DEFAULT 0;
ALTER TABLE "usage_events" ADD COLUMN IF NOT EXISTS "generation_tok_per_sec" double precision NOT NULL DEFAULT 0;
`;

/**
 * In older databases, deleting a deployment deletes its leases too, and the gateway then forgets
 * machines that still run. Replaces that foreign key, whose name depends on whether this file or
 * drizzle-kit has created the table. This can run for every request, so it only changes a key that
 * is still the old one, in a single statement that a second one at the same time doesn't break.
 */
async function keepLeasesOfDeletedDeployments(db: AppDatabase) {
  const { rows } = await (db as any).execute(sql`
    SELECT "conname" FROM "pg_constraint"
    WHERE "contype" = 'f' AND "confdeltype" <> 'n'
      AND "conrelid" = '"worker_leases"'::regclass AND "confrelid" = '"deployments"'::regclass
  `);
  for (const { conname } of rows as { conname: string }[]) {
    await (db as any).execute(sql`
      ALTER TABLE "worker_leases"
        DROP CONSTRAINT IF EXISTS ${sql.identifier(conname)},
        DROP CONSTRAINT IF EXISTS "worker_leases_deployment_id_fkey",
        ADD CONSTRAINT "worker_leases_deployment_id_fkey"
          FOREIGN KEY ("deployment_id") REFERENCES "deployments"("id") ON DELETE SET NULL
    `);
  }
}

export async function bootstrapSchema(db: AppDatabase, pglite: PGlite | null = null) {
  if (pglite) {
    await pglite.exec(BOOTSTRAP_DDL);
  } else {
    const statements = BOOTSTRAP_DDL.split(";")
      .map((s) => s.trim())
      .filter((s) => s.length > 0);
    for (const stmt of statements) {
      await (db as any).execute(sql.raw(stmt));
    }
  }
  await keepLeasesOfDeletedDeployments(db);
}
