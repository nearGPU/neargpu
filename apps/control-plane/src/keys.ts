import { type AppDatabase, and, apikey, desc, eq } from "@neargpu/db";

export interface CreateInferenceKeyInput {
  userId: string;
  name: string;
  allowedModels?: string[];
  organizationId?: string;
  providerId?: string | null;
}

export interface VerifiedKeyResult {
  valid: boolean;
  keyId?: string;
  userId?: string;
  organizationId?: string;
  allowedModels?: string[];
  providerId?: string | null;
}

export async function sha256Hex(raw: string): Promise<string> {
  const bytes = new TextEncoder().encode(raw);
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return Array.from(new Uint8Array(digest))
    .map((b) => b.toString(16).padStart(2, "0"))
    .join("");
}

function randomBase62(length: number): string {
  const alphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  const bytes = crypto.getRandomValues(new Uint8Array(length));
  let out = "";
  for (const b of bytes) {
    out += alphabet[b % alphabet.length];
  }
  return out;
}

export async function issueInferenceApiKey(
  db: AppDatabase,
  input: CreateInferenceKeyInput,
  explicitRawKey?: string,
) {
  const rawKey = explicitRawKey ?? `ngpu_sk_${randomBase62(32)}`;
  const hashed = await sha256Hex(rawKey);
  const id = crypto.randomUUID();
  const metadata = JSON.stringify({
    organizationId: input.organizationId ?? null,
    allowedModels: input.allowedModels ?? ["*"],
    providerId: input.providerId ?? null,
  });

  await db.insert(apikey).values({
    id,
    name: input.name,
    prefix: "ngpu_sk_",
    start: rawKey.slice(0, 12),
    key: hashed,
    userId: input.userId,
    enabled: true,
    metadata,
  });

  return {
    id,
    name: input.name,
    prefix: rawKey.slice(0, 12),
    providerId: input.providerId ?? null,
    rawKey,
  };
}

export async function ensureBootstrapInferenceApiKey(
  db: AppDatabase,
  input: CreateInferenceKeyInput,
  rawKey: string,
) {
  const hashed = await sha256Hex(rawKey);
  const existing = await db
    .select({
      id: apikey.id,
      enabled: apikey.enabled,
    })
    .from(apikey)
    .where(eq(apikey.key, hashed))
    .limit(1);

  if (existing[0]) {
    return {
      id: existing[0].id,
      created: false,
      enabled: existing[0].enabled ?? true,
    };
  }

  const issued = await issueInferenceApiKey(db, input, rawKey);
  return {
    id: issued.id,
    created: true,
    enabled: true,
  };
}

export async function verifyInferenceApiKey(
  db: AppDatabase,
  rawToken: string,
): Promise<VerifiedKeyResult> {
  if (!rawToken.startsWith("ngpu_sk_")) {
    return { valid: false };
  }
  const hashed = await sha256Hex(rawToken);
  const rows = await db.select().from(apikey).where(eq(apikey.key, hashed)).limit(1);

  const record = rows[0];
  if (!record || record.enabled === false) {
    return { valid: false };
  }
  if (record.expiresAt && record.expiresAt.getTime() < Date.now()) {
    return { valid: false };
  }

  let parsedMeta: {
    organizationId?: string | null;
    allowedModels?: string[];
    providerId?: string | null;
  } = {};
  if (record.metadata) {
    try {
      parsedMeta = JSON.parse(record.metadata);
    } catch {
      parsedMeta = {};
    }
  }

  await db
    .update(apikey)
    .set({
      requestCount: (record.requestCount ?? 0) + 1,
      lastRequest: new Date(),
    })
    .where(eq(apikey.id, record.id));

  return {
    valid: true,
    keyId: record.id,
    userId: record.userId,
    organizationId: parsedMeta.organizationId ?? undefined,
    allowedModels: parsedMeta.allowedModels ?? ["*"],
    providerId: parsedMeta.providerId ?? null,
  };
}

export async function listInferenceApiKeys(db: AppDatabase, userId: string) {
  const rows = await db
    .select()
    .from(apikey)
    .where(eq(apikey.userId, userId))
    .orderBy(desc(apikey.createdAt));

  return rows.map((row) => {
    let parsedMeta: {
      organizationId?: string | null;
      allowedModels?: string[];
      providerId?: string | null;
    } = {};
    if (row.metadata) {
      try {
        parsedMeta = JSON.parse(row.metadata);
      } catch {
        parsedMeta = {};
      }
    }
    return {
      id: row.id,
      name: row.name,
      prefix: row.prefix,
      start: row.start,
      enabled: row.enabled ?? true,
      requestCount: row.requestCount ?? 0,
      lastRequest: row.lastRequest,
      createdAt: row.createdAt,
      organizationId: parsedMeta.organizationId ?? null,
      allowedModels: parsedMeta.allowedModels ?? ["*"],
      providerId: parsedMeta.providerId ?? null,
    };
  });
}

export async function revokeInferenceApiKey(
  db: AppDatabase,
  userId: string,
  keyId: string,
): Promise<boolean> {
  const existing = await db
    .select({ id: apikey.id })
    .from(apikey)
    .where(and(eq(apikey.id, keyId), eq(apikey.userId, userId)))
    .limit(1);

  if (existing.length === 0) {
    return false;
  }

  await db
    .update(apikey)
    .set({
      enabled: false,
      updatedAt: new Date(),
    })
    .where(and(eq(apikey.id, keyId), eq(apikey.userId, userId)));
  return true;
}
