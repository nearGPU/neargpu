export interface ControlPlaneSecrets {
  /** Signs sessions. */
  auth: string;
  /** The Gateway sends it in `x-internal-secret`. */
  internal: string;
  /** Encrypts provider credentials at rest. */
  credentials: string;
}

/** `process.env`, or the bindings of a Worker. */
export type SecretsEnv =
  | Record<string, string | undefined>
  | {
      BETTER_AUTH_SECRET?: string;
      INTERNAL_CONTROL_SECRET?: string;
      PROVIDER_CREDENTIALS_KEY?: string;
    };

// Anyone can read these two here, so only a server on someone's own machine may use them.
const PUBLIC_AUTH_SECRET = "dev-only-neargpu-control-secret-min-32-chars!!";
/** The Gateway's default as well, so that both work together without any configuration. */
const PUBLIC_INTERNAL_SECRET = "dev-internal-gateway-secret";

export class MissingSecretsError extends Error {
  override name = "MissingSecretsError";

  constructor(names: string[]) {
    super(
      `Missing secrets: ${names.join(", ")}. Set each one to a random value of its own, for example from \`openssl rand -base64 32\`. A blank value or one from the source code counts as missing. See docs/cloud-deployment.md.`,
    );
  }
}

/** For every Control Plane that others can reach. Throws when a secret is missing. */
export function hostedSecrets(env: SecretsEnv): ControlPlaneSecrets {
  const auth = env.BETTER_AUTH_SECRET ?? "";
  const internal = env.INTERNAL_CONTROL_SECRET ?? "";
  const credentials = env.PROVIDER_CREDENTIALS_KEY ?? auth;

  const missing: string[] = [];
  if (!isSecret(auth)) missing.push("BETTER_AUTH_SECRET");
  if (!isSecret(internal)) missing.push("INTERNAL_CONTROL_SECRET");
  if (env.PROVIDER_CREDENTIALS_KEY !== undefined && !isSecret(credentials)) {
    missing.push("PROVIDER_CREDENTIALS_KEY");
  }
  if (missing.length > 0) throw new MissingSecretsError(missing);
  return { auth, internal, credentials };
}

/** For a server that seeds the local defaults, whose operator password is public too. */
export function localSecrets(env: SecretsEnv): ControlPlaneSecrets {
  const auth = env.BETTER_AUTH_SECRET ?? PUBLIC_AUTH_SECRET;
  return {
    auth,
    internal: env.INTERNAL_CONTROL_SECRET ?? PUBLIC_INTERNAL_SECRET,
    credentials: env.PROVIDER_CREDENTIALS_KEY ?? auth,
  };
}

function isSecret(value: string) {
  return value.trim() !== "" && value !== PUBLIC_AUTH_SECRET && value !== PUBLIC_INTERNAL_SECRET;
}
