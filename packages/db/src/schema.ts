import {
  boolean,
  doublePrecision,
  integer,
  jsonb,
  pgTable,
  text,
  timestamp,
} from "drizzle-orm/pg-core";

// ============================================================================
// Better Auth Core + Organization + API Key Tables (PostgreSQL)
// ============================================================================

export const user = pgTable("user", {
  id: text("id").primaryKey(),
  name: text("name").notNull(),
  email: text("email").notNull().unique(),
  emailVerified: boolean("email_verified").notNull().default(false),
  image: text("image"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
});

export const session = pgTable("session", {
  id: text("id").primaryKey(),
  expiresAt: timestamp("expires_at").notNull(),
  token: text("token").notNull().unique(),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
  ipAddress: text("ip_address"),
  userAgent: text("user_agent"),
  userId: text("user_id")
    .notNull()
    .references(() => user.id, { onDelete: "cascade" }),
  activeOrganizationId: text("active_organization_id"),
});

export const account = pgTable("account", {
  id: text("id").primaryKey(),
  accountId: text("account_id").notNull(),
  providerId: text("provider_id").notNull(),
  userId: text("user_id")
    .notNull()
    .references(() => user.id, { onDelete: "cascade" }),
  accessToken: text("access_token"),
  refreshToken: text("refresh_token"),
  idToken: text("id_token"),
  accessTokenExpiresAt: timestamp("access_token_expires_at"),
  refreshTokenExpiresAt: timestamp("refresh_token_expires_at"),
  scope: text("scope"),
  password: text("password"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
});

export const verification = pgTable("verification", {
  id: text("id").primaryKey(),
  identifier: text("identifier").notNull(),
  value: text("value").notNull(),
  expiresAt: timestamp("expires_at").notNull(),
  createdAt: timestamp("created_at").defaultNow(),
  updatedAt: timestamp("updated_at").defaultNow(),
});

export const organization = pgTable("organization", {
  id: text("id").primaryKey(),
  name: text("name").notNull(),
  slug: text("slug").unique(),
  logo: text("logo"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  metadata: text("metadata"),
});

export const member = pgTable("member", {
  id: text("id").primaryKey(),
  organizationId: text("organization_id")
    .notNull()
    .references(() => organization.id, { onDelete: "cascade" }),
  userId: text("user_id")
    .notNull()
    .references(() => user.id, { onDelete: "cascade" }),
  role: text("role").notNull().default("member"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
});

export const invitation = pgTable("invitation", {
  id: text("id").primaryKey(),
  organizationId: text("organization_id")
    .notNull()
    .references(() => organization.id, { onDelete: "cascade" }),
  email: text("email").notNull(),
  role: text("role"),
  status: text("status").notNull().default("pending"),
  expiresAt: timestamp("expires_at").notNull(),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  inviterId: text("inviter_id")
    .notNull()
    .references(() => user.id, { onDelete: "cascade" }),
});

export const deviceCode = pgTable("device_code", {
  id: text("id").primaryKey(),
  deviceCode: text("device_code").notNull(),
  userCode: text("user_code").notNull(),
  userId: text("user_id"),
  expiresAt: timestamp("expires_at").notNull(),
  status: text("status").notNull(),
  lastPolledAt: timestamp("last_polled_at"),
  pollingInterval: integer("polling_interval"),
  clientId: text("client_id"),
  scope: text("scope"),
});

export const apikey = pgTable("apikey", {
  id: text("id").primaryKey(),
  name: text("name"),
  start: text("start"),
  prefix: text("prefix"),
  key: text("key").notNull(),
  userId: text("user_id")
    .notNull()
    .references(() => user.id, { onDelete: "cascade" }),
  refillInterval: integer("refill_interval"),
  refillAmount: integer("refill_amount"),
  lastRefillAt: timestamp("last_refill_at"),
  enabled: boolean("enabled").default(true),
  rateLimitEnabled: boolean("rate_limit_enabled").default(true),
  rateLimitTimeWindow: integer("rate_limit_time_window"),
  rateLimitMax: integer("rate_limit_max"),
  requestCount: integer("request_count").default(0),
  remaining: integer("remaining"),
  lastRequest: timestamp("last_request"),
  expiresAt: timestamp("expires_at"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
  permissions: text("permissions"),
  metadata: text("metadata"),
});

// ============================================================================
// nearGPU Domain Tables
// ============================================================================

export type ProviderKind =
  "aws-ec2" | "akash" | "openstack" | "prime-intellect" | "runpod" | "remote-node";

export type EngineKind = "llama-server" | "mistral-rs" | "mlx" | "splash";

export type SpeculativeDecodingMode =
  "ngram-mod" | "ngram-simple" | "ngram-cache" | "draft-simple" | "draft-eagle3" | "draft-dflash2";

export type SpeculativeDraftSampling = "greedy" | "probabilistic";

export interface SpeculativeDecodingConfig {
  mode: SpeculativeDecodingMode;
  nMin?: number;
  nMax?: number;
  nMatch?: number;
  draftModelS3Uri?: string;
  draftSampling?: SpeculativeDraftSampling;
}

export interface ModelEngineConfig {
  contextLength: number;
  toolCallGrammar: boolean;
  cacheReuseTokens: number;
  speculativeDecoding?: SpeculativeDecodingConfig;
  extraArgs?: string[];
}

export interface DeploymentLoraBinding {
  id: string;
  scale?: number;
}

export type AdaptationJobKind = "imatrix-quantize" | "finetune";

export type AdaptationJobStatus =
  "pending" | "running" | "completed" | "failed" | "promoted" | "rejected";

export interface AdaptationJobParams {
  chunks?: number;
  epochs?: number;
  learningRate?: number;
  allowRequantize?: boolean;
}

export const computeProviders = pgTable("compute_providers", {
  id: text("id").primaryKey(),
  organizationId: text("organization_id").references(() => organization.id, {
    onDelete: "cascade",
  }),
  name: text("name").notNull(),
  kind: text("kind").$type<ProviderKind>().notNull(),
  endpointUrl: text("endpoint_url"), // e.g., https://127.0.0.1:9297 for aws-emulator
  region: text("region").notNull().default("us-east-1"),
  encryptedCredentials: text("encrypted_credentials"),
  enabled: boolean("enabled").notNull().default(true),
  createdAt: timestamp("created_at").notNull().defaultNow(),
});

export const models = pgTable("models", {
  id: text("id").primaryKey(), // e.g., "qwen-coder"
  displayName: text("display_name").notNull(),
  hfRepo: text("hf_repo").notNull(),
  s3Uri: text("s3_uri").notNull(), // e.g., "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"
  format: text("format").notNull().default("gguf"), // "gguf" | "safetensors"
  engine: text("engine").$type<EngineKind>().notNull().default("llama-server"),
  vramRequiredMb: integer("vram_required_mb").notNull().default(4096),
  engineConfig: jsonb("engine_config").$type<ModelEngineConfig>().notNull().default({
    contextLength: 32768,
    toolCallGrammar: true,
    cacheReuseTokens: 256,
  }),
  createdAt: timestamp("created_at").notNull().defaultNow(),
});

export const loraAdapters = pgTable("lora_adapters", {
  id: text("id").primaryKey(),
  name: text("name").notNull(),
  baseModelId: text("base_model_id").references(() => models.id, {
    onDelete: "set null",
  }),
  s3Uri: text("s3_uri").notNull(),
  defaultScale: doublePrecision("default_scale").notNull().default(1.0),
  createdAt: timestamp("created_at").notNull().defaultNow(),
});

export const deployments = pgTable("deployments", {
  id: text("id").primaryKey(),
  modelId: text("model_id")
    .notNull()
    .references(() => models.id, { onDelete: "cascade" }),
  providerId: text("provider_id")
    .notNull()
    .references(() => computeProviders.id, { onDelete: "restrict" }),
  fallbackProviderIds: jsonb("fallback_provider_ids").$type<string[]>().notNull().default([]),
  loraAdapters: jsonb("lora_adapters").$type<DeploymentLoraBinding[]>().notNull().default([]),
  instanceType: text("instance_type").notNull().default("g6e.xlarge"),
  fallbackInstanceTypes: jsonb("fallback_instance_types").$type<string[]>().notNull().default([]),
  minReplicas: integer("min_replicas").notNull().default(0),
  maxReplicas: integer("max_replicas").notNull().default(2),
  maxConcurrentPerWorker: integer("max_concurrent_per_worker").notNull().default(4),
  idleTimeoutSec: integer("idle_timeout_sec").notNull().default(600),
  status: text("status").notNull().default("scaled_to_zero"), // "scaled_to_zero" | "provisioning" | "ready" | "draining"
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
});

export const adaptationJobs = pgTable("adaptation_jobs", {
  id: text("id").primaryKey(),
  kind: text("kind").$type<AdaptationJobKind>().notNull(),
  baseModelId: text("base_model_id").references(() => models.id, {
    onDelete: "set null",
  }),
  baseS3Uri: text("base_s3_uri").notNull(),
  datasetS3Uri: text("dataset_s3_uri").notNull(),
  outputS3Uri: text("output_s3_uri").notNull(),
  targetQuant: text("target_quant"),
  params: jsonb("params").$type<AdaptationJobParams>().notNull().default({}),
  status: text("status").$type<AdaptationJobStatus>().notNull().default("pending"),
  baselineScorePct: doublePrecision("baseline_score_pct"),
  candidateScorePct: doublePrecision("candidate_score_pct"),
  errorMessage: text("error_message"),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
});

/** One row for each rented machine. Only the gateway deletes it, once the machine is gone. */
export const workerLeases = pgTable("worker_leases", {
  workerId: text("worker_id").primaryKey(),
  deploymentId: text("deployment_id").references(() => deployments.id, {
    onDelete: "set null",
  }),
  modelId: text("model_id").notNull(),
  providerId: text("provider_id").notNull(),
  providerInstanceId: text("provider_instance_id").notNull(),
  /** Empty until the worker has joined */
  inferenceBaseUrl: text("inference_base_url").notNull(),
  /** SHA-256 of the token with which the machine's worker identifies itself */
  joinTokenHash: text("join_token_hash"),
  engine: text("engine").$type<EngineKind>(),
  idleTimeoutSec: integer("idle_timeout_sec").notNull().default(600),
  createdAt: timestamp("created_at").notNull().defaultNow(),
  updatedAt: timestamp("updated_at").notNull().defaultNow(),
});

export const usageEvents = pgTable("usage_events", {
  id: text("id").primaryKey(),
  apiKeyId: text("api_key_id"),
  deploymentId: text("deployment_id").references(() => deployments.id, {
    onDelete: "set null",
  }),
  modelId: text("model_id").notNull(),
  providerId: text("provider_id"),
  workerId: text("worker_id"),
  engine: text("engine").$type<EngineKind>(),
  engineVersion: text("engine_version"),
  promptTokens: integer("prompt_tokens").notNull().default(0),
  completionTokens: integer("completion_tokens").notNull().default(0),
  cachedTokens: integer("cached_tokens").notNull().default(0),
  promptTokPerSec: doublePrecision("prompt_tok_per_sec").notNull().default(0),
  generationTokPerSec: doublePrecision("generation_tok_per_sec").notNull().default(0),
  ttftMs: integer("ttft_ms").notNull().default(0),
  coldStartMs: integer("cold_start_ms").notNull().default(0),
  totalLatencyMs: integer("total_latency_ms").notNull().default(0),
  createdAt: timestamp("created_at").notNull().defaultNow(),
});
