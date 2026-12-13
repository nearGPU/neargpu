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
): Promise<NgpuConfig> {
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

  return {
    controlPlaneUrl: (
      env.NGPU_CONTROL_PLANE_URL ??
      stored.controlPlaneUrl ??
      DEFAULT_CONTROL_PLANE_URL
    ).replace(/\/+$/, ""),
    gatewayUrl: (
      env.NGPU_GATEWAY_URL ??
      stored.gatewayUrl ??
      DEFAULT_GATEWAY_URL
    ).replace(/\/+$/, ""),
    token: env.NGPU_TOKEN ?? stored.token,
    clusterToken: env.NGPU_CLUSTER_TOKEN ?? stored.clusterToken,
    email: stored.email,
  };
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
