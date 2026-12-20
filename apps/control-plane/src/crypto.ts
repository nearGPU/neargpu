export interface ProviderRuntimeCredentials {
  apiKey?: string;
  awsAccessKeyId?: string;
  awsSecretAccessKey?: string;
  awsSessionToken?: string;
  s3EndpointUrl?: string;
  s3Region?: string;
  s3AccessKeyId?: string;
  s3SecretAccessKey?: string;
}

function bytesToBase64(bytes: Uint8Array): string {
  let binary = "";
  for (const b of bytes) {
    binary += String.fromCharCode(b);
  }
  return btoa(binary);
}

function base64ToBytes(b64: string): Uint8Array<ArrayBuffer> {
  const binary = atob(b64);
  const out = new Uint8Array(new ArrayBuffer(binary.length));
  for (let i = 0; i < binary.length; i++) {
    out[i] = binary.charCodeAt(i);
  }
  return out;
}

async function deriveAesGcmKey(
  secret: string,
  usage: Array<"encrypt" | "decrypt">,
): Promise<CryptoKey> {
  const raw = new TextEncoder().encode(secret);
  const hash = await crypto.subtle.digest("SHA-256", raw);
  return crypto.subtle.importKey(
    "raw",
    hash,
    { name: "AES-GCM" },
    false,
    usage,
  );
}

/**
 * Encrypts provider runtime credentials using WebCrypto AES-256-GCM (portable across Bun, Node.js, and Cloudflare Workers).
 * Format: `v1:<12-byte-iv-base64>:<ciphertext-with-tag-base64>`
 */
export async function encryptProviderCredentials(
  credentials: ProviderRuntimeCredentials,
  secret: string,
): Promise<string> {
  const key = await deriveAesGcmKey(secret, ["encrypt"]);
  const iv = crypto.getRandomValues(new Uint8Array(12));
  const plaintext = new TextEncoder().encode(JSON.stringify(credentials));
  const encrypted = await crypto.subtle.encrypt(
    { name: "AES-GCM", iv },
    key,
    plaintext,
  );
  return `v1:${bytesToBase64(iv)}:${bytesToBase64(new Uint8Array(encrypted))}`;
}

export async function decryptProviderCredentials(
  envelope: string,
  secret: string,
): Promise<ProviderRuntimeCredentials> {
  const parts = envelope.split(":");
  if (parts.length !== 3 || parts[0] !== "v1") {
    throw new Error("Unsupported encrypted credentials envelope version");
  }
  const iv = base64ToBytes(parts[1]!);
  const ciphertext = base64ToBytes(parts[2]!);
  const key = await deriveAesGcmKey(secret, ["decrypt"]);
  const decrypted = await crypto.subtle.decrypt(
    { name: "AES-GCM", iv },
    key,
    ciphertext,
  );
  const json = new TextDecoder().decode(decrypted);
  return JSON.parse(json) as ProviderRuntimeCredentials;
}
