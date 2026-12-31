import { chmod, mkdir, readFile, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { dirname, join } from "node:path";

export interface NgpuConfig {
  controlPlaneUrl: string;
  gatewayUrl: string;
  token?: string;
  clusterToken?: string;
  email?: string;
}

/** What a command works with: its flags, then the environment variables, then the file. */
export interface ConfigInUse extends NgpuConfig {
  /** The Control Plane that the stored login is for, if another one is in use. */
  loginIsFor?: string;
  /** The Gateway that the stored cluster token is for, if another one is in use. */
  clusterTokenIsFor?: string;
}

/** What a call to the catalog needs: the Control Plane, and a login or the reason why there is none. */
export type CatalogAccess = Pick<ConfigInUse, "controlPlaneUrl" | "token" | "loginIsFor">;

export const DEFAULT_CONTROL_PLANE_URL = "http://127.0.0.1:3001";
export const DEFAULT_GATEWAY_URL = "http://127.0.0.1:8080";

export function resolveConfigPath(
  overridePath?: string,
  env: Record<string, string | undefined> = process.env,
): string {
  if (overridePath && overridePath.trim().length > 0) {
    return overridePath.trim();
  }
  if (env.NGPU_CONFIG_PATH && env.NGPU_CONFIG_PATH.trim().length > 0) {
    return env.NGPU_CONFIG_PATH.trim();
  }
  return join(homedir(), ".config", "neargpu", "config.json");
}

export async function loadConfig(
  overridePath?: string,
  env: Record<string, string | undefined> = process.env,
  flags: Partial<NgpuConfig> = {},
): Promise<ConfigInUse> {
  const path = resolveConfigPath(overridePath, env);
  let stored: Partial<NgpuConfig> = {};
  try {
    const raw = await readFile(path, "utf8");
    const parsed = JSON.parse(raw) as Partial<NgpuConfig>;
    if (parsed && typeof parsed === "object") {
      stored = parsed;
    }
  } catch {
    // Missing or unreadable config falls back to defaults + environment overrides.
  }

  const storedControlPlaneUrl = stored.controlPlaneUrl ?? DEFAULT_CONTROL_PLANE_URL;
  const storedGatewayUrl = stored.gatewayUrl ?? DEFAULT_GATEWAY_URL;
  const controlPlaneUrl =
    flags.controlPlaneUrl ?? env.NGPU_CONTROL_PLANE_URL ?? storedControlPlaneUrl;
  const gatewayUrl = flags.gatewayUrl ?? env.NGPU_GATEWAY_URL ?? storedGatewayUrl;
  const login = secretFor(
    controlPlaneUrl,
    flags.token ?? env.NGPU_TOKEN,
    stored.token,
    storedControlPlaneUrl,
  );
  const clusterToken = secretFor(
    gatewayUrl,
    flags.clusterToken ?? env.NGPU_CLUSTER_TOKEN,
    stored.clusterToken,
    storedGatewayUrl,
  );
  return {
    controlPlaneUrl: controlPlaneUrl.replace(/\/+$/, ""),
    gatewayUrl: gatewayUrl.replace(/\/+$/, ""),
    token: login.secret,
    loginIsFor: login.isFor,
    clusterToken: clusterToken.secret,
    clusterTokenIsFor: clusterToken.isFor,
    email: stored.email,
  };
}

/**
 * Picks the secret for an address. A stored one only goes to the server that is stored beside it, because
 * a flag or a variable can name any other. One that comes from a flag or a variable itself goes to the
 * address in use: the operator has just chosen both.
 */
function secretFor(
  address: string,
  given: string | undefined,
  stored: string | undefined,
  storedAddress: string,
): { secret?: string; isFor?: string } {
  if (given !== undefined || !stored) return { secret: given };
  const server = serverOf(storedAddress);
  if (server !== undefined && server === serverOf(address)) return { secret: stored };
  return { isFor: server ?? storedAddress };
}

/** The scheme, host and port of an address, or nothing if no HTTP server can have it. */
export function serverOf(address: string): string | undefined {
  if (!URL.canParse(address)) return undefined;
  const { protocol, origin } = new URL(address);
  return protocol === "http:" || protocol === "https:" ? origin : undefined;
}

/** Says why the stored login isn't used, if it is for another Control Plane. */
export function aboutOtherLogin(cfg: CatalogAccess): string | undefined {
  return (
    cfg.loginIsFor &&
    `The stored login is for ${cfg.loginIsFor}, so it isn't sent to ${cfg.controlPlaneUrl}. Pass \`--token <bearer>\`, or log in there with \`ngpu login\`, which replaces the stored login unless \`NGPU_CONFIG_PATH\` names another file.`
  );
}

/** Says why the stored cluster token isn't used, if it is for another Gateway. */
export function aboutOtherClusterToken(cfg: ConfigInUse): string | undefined {
  return (
    cfg.clusterTokenIsFor &&
    `The stored cluster token is for ${cfg.clusterTokenIsFor}, so it isn't used for ${cfg.gatewayUrl}. Pass \`--cluster-token <secret>\` if that Gateway asks for one.`
  );
}

/** The login for the Control Plane in use, or an error that says how to get one. */
export function requireToken(cfg: CatalogAccess): string {
  if (cfg.token) return cfg.token;
  throw new Error(
    aboutOtherLogin(cfg) ?? "Not authenticated. Run `ngpu login` first or pass `--token <bearer>`.",
  );
}

export async function saveConfig(
  config: NgpuConfig,
  overridePath?: string,
  env: Record<string, string | undefined> = process.env,
): Promise<string> {
  const path = resolveConfigPath(overridePath, env);
  const normalized: NgpuConfig = {
    controlPlaneUrl: config.controlPlaneUrl.replace(/\/+$/, ""),
    gatewayUrl: config.gatewayUrl.replace(/\/+$/, ""),
    ...(config.token ? { token: config.token } : {}),
    ...(config.clusterToken ? { clusterToken: config.clusterToken } : {}),
    ...(config.email ? { email: config.email } : {}),
  };

  await mkdir(dirname(path), { recursive: true, mode: 0o700 });
  await writeFile(path, `${JSON.stringify(normalized, null, 2)}\n`, {
    encoding: "utf8",
    mode: 0o600,
  });
  await chmod(path, 0o600);
  return path;
}
