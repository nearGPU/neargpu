#!/usr/bin/env bun
import { existsSync } from "node:fs";
import { basename } from "node:path";
import { parseArgs } from "node:util";
import {
  type NgpuConfig,
  loadConfig,
  resolveConfigPath,
  saveConfig,
} from "./config.ts";

export interface SpawnCommandRequest {
  cmd: string[];
  env: Record<string, string | undefined>;
}

export interface DeviceCodePrompt {
  deviceCode: string;
  userCode: string;
  verificationUri: string;
  verificationUriComplete?: string;
  intervalSec: number;
  expiresInSec: number;
}

export interface CliDeps {
  fetchImpl: typeof fetch;
  spawnCommand: (req: SpawnCommandRequest) => Promise<number>;
  stdout: (line: string) => void;
  stderr: (line: string) => void;
  configPath?: string;
  env: Record<string, string | undefined>;
  sleepMs: (ms: number) => Promise<void>;
  onDeviceCode?: (prompt: DeviceCodePrompt) => Promise<void> | void;
}

function defaultNodeAgentBin(env: Record<string, string | undefined>): string {
  if (env.NODE_AGENT_BIN && env.NODE_AGENT_BIN.trim().length > 0) {
    return env.NODE_AGENT_BIN.trim();
  }
  if (existsSync("./target/debug/neargpu-node-agent")) {
    return "./target/debug/neargpu-node-agent";
  }
  if (existsSync("./target/release/neargpu-node-agent")) {
    return "./target/release/neargpu-node-agent";
  }
  return "neargpu-node-agent";
}

async function defaultSpawnCommand(req: SpawnCommandRequest): Promise<number> {
  const cleanEnv: Record<string, string> = {};
  for (const [k, v] of Object.entries(req.env)) {
    if (typeof v === "string") {
      cleanEnv[k] = v;
    }
  }
  const proc = Bun.spawn({
    cmd: req.cmd,
    env: cleanEnv,
    stdout: "inherit",
    stderr: "inherit",
    stdin: "inherit",
  });
  const forwardSigterm = () => {
    try {
      proc.kill("SIGTERM");
    } catch {
      // ignore
    }
  };
  const forwardSigint = () => {
    try {
      proc.kill("SIGINT");
    } catch {
      // ignore
    }
  };
  process.on("SIGTERM", forwardSigterm);
  process.on("SIGINT", forwardSigint);
  try {
    return await proc.exited;
  } finally {
    process.off("SIGTERM", forwardSigterm);
    process.off("SIGINT", forwardSigint);
  }
}

function createDefaultDeps(): CliDeps {
  return {
    fetchImpl: globalThis.fetch,
    spawnCommand: defaultSpawnCommand,
    stdout: (line) => console.log(line),
    stderr: (line) => console.error(line),
    env: process.env,
    sleepMs: (ms) => new Promise((resolve) => setTimeout(resolve, ms)),
  };
}

function usageText(): string {
  return [
    "ngpu — nearGPU — Scale-to-Zero GPU Inference Operator CLI",
    "",
    "Usage:",
    "  ngpu login [--email <addr> --password <pw> [--name <name>] [--sign-up]] [--device]",
    "  ngpu providers list [--json]",
    "  ngpu providers add --id <id> --name <name> --kind <aws-ec2|akash|openstack|prime-intellect|runpod|remote-node> [options]",
    "  ngpu models list [--json]",
    "  ngpu models push --id <id> --s3-uri <s3://bucket/key> [--file <local.gguf> | --skip-seed] [options]",
    "  ngpu deployments list [--json]",
    "  ngpu deployments create --id <id> --model <modelId> --provider <providerId> [--fallback-providers <id1,id2>] [options]",
    "  ngpu keys list [--json]",
    "  ngpu keys create [--name <label>] [--models <id1,id2>] [--json]",
    "  ngpu keys revoke <keyId> [--json]",
    "  ngpu node join [--gateway-url <url>] [--cluster-token <token>] [--node-id <id>] [--vram-mb <mb>] [--once]",
    "  ngpu fleet [--json]",
    "  ngpu usage [--model <modelId>] [--key-id <apiKeyId>] [--limit <n>] [--json]",
    "",
    "Global options:",
    "  --control-plane-url <url>   Control Plane base URL (default: http://127.0.0.1:3001)",
    "  --gateway-url <url>         Inference Gateway base URL (default: http://127.0.0.1:8080)",
    "  --token <bearer>            Better Auth operator session Bearer token",
    "  --cluster-token <secret>    Gateway x-cluster-token for /internal/fleet and /internal/tunnel",
    "  --config <path>             Override config file path (default: ~/.config/neargpu/config.json)",
    "  --json                      Emit machine-readable JSON output",
    "  --help, -h                  Show help",
  ].join("\n");
}

function asString(val: string | boolean | undefined): string | undefined {
  return typeof val === "string" && val.trim().length > 0
    ? val.trim()
    : undefined;
}

function asInt(
  val: string | boolean | undefined,
  flagName: string,
): number | undefined {
  const str = asString(val);
  if (str === undefined) return undefined;
  const n = Number.parseInt(str, 10);
  if (!Number.isFinite(n)) {
    throw new Error(`Expected integer for --${flagName}, received '${str}'`);
  }
  return n;
}

function splitCsv(val: string | boolean | undefined): string[] {
  const str = asString(val);
  if (!str) return [];
  return str
    .split(",")
    .map((item) => item.trim())
    .filter((item) => item.length > 0);
}

async function readJsonSafe(res: Response): Promise<Record<string, unknown>> {
  const text = await res.text();
  if (!text) return {};
  try {
    const parsed = JSON.parse(text) as unknown;
    return parsed && typeof parsed === "object"
      ? (parsed as Record<string, unknown>)
      : { raw: text };
  } catch {
    return { raw: text };
  }
}

function requireToken(cfg: NgpuConfig): string {
  if (!cfg.token) {
    throw new Error(
      "Not authenticated. Run `ngpu login` first or pass `--token <bearer>`.",
    );
  }
  return cfg.token;
}

export async function runNgpuCli(
  argv: string[],
  customDeps: Partial<CliDeps> = {},
): Promise<number> {
  const deps: CliDeps = { ...createDefaultDeps(), ...customDeps };

  const parsed = parseArgs({
    args: argv,
    allowPositionals: true,
    strict: false,
    options: {
      help: { type: "boolean", short: "h" },
      json: { type: "boolean" },
      config: { type: "string" },
      "control-plane-url": { type: "string" },
      "gateway-url": { type: "string" },
      token: { type: "string" },
      "cluster-token": { type: "string" },
      // login
      email: { type: "string" },
      password: { type: "string" },
      name: { type: "string" },
      "sign-up": { type: "boolean" },
      device: { type: "boolean" },
      "client-id": { type: "string" },
      "poll-interval-ms": { type: "string" },
      "timeout-sec": { type: "string" },
      // providers
      id: { type: "string" },
      kind: { type: "string" },
      "endpoint-url": { type: "string" },
      region: { type: "string" },
      "api-key": { type: "string" },
      "aws-access-key-id": { type: "string" },
      "aws-secret-access-key": { type: "string" },
      "aws-session-token": { type: "string" },
      "s3-endpoint-url": { type: "string" },
      "s3-region": { type: "string" },
      "s3-access-key-id": { type: "string" },
      "s3-secret-access-key": { type: "string" },
      // models
      file: { type: "string" },
      "s3-uri": { type: "string" },
      "hf-repo": { type: "string" },
      format: { type: "string" },
      engine: { type: "string" },
      "vram-mb": { type: "string" },
      "context-length": { type: "string" },
      "skip-seed": { type: "boolean" },
      "node-agent-bin": { type: "string" },
      // deployments
      model: { type: "string" },
      "model-id": { type: "string" },
      provider: { type: "string" },
      "provider-id": { type: "string" },
      "fallback-providers": { type: "string" },
      "instance-type": { type: "string" },
      "min-replicas": { type: "string" },
      "max-replicas": { type: "string" },
      "max-concurrent": { type: "string" },
      "max-concurrent-per-worker": { type: "string" },
      "idle-timeout": { type: "string" },
      "idle-timeout-sec": { type: "string" },
      // keys & usage
      models: { type: "string" },
      org: { type: "string" },
      "key-id": { type: "string" },
      limit: { type: "string" },
      // node join
      "node-id": { type: "string" },
      "cache-dir": { type: "string" },
      once: { type: "boolean" },
    },
  });

  const opts = parsed.values;
  const pos = parsed.positionals;

  if (opts.help || pos.length === 0) {
    deps.stdout(usageText());
    return 0;
  }

  const configOverride = asString(opts.config) ?? deps.configPath;
  const storedCfg = await loadConfig(configOverride, deps.env);

  const cfg: NgpuConfig = {
    controlPlaneUrl: (
      asString(opts["control-plane-url"]) ?? storedCfg.controlPlaneUrl
    ).replace(/\/+$/, ""),
    gatewayUrl: (
      asString(opts["gateway-url"]) ?? storedCfg.gatewayUrl
    ).replace(/\/+$/, ""),
    token: asString(opts.token) ?? storedCfg.token,
    clusterToken: asString(opts["cluster-token"]) ?? storedCfg.clusterToken,
    email: storedCfg.email,
  };

  const emitJson = Boolean(opts.json);
  const cmd = pos[0];
  const sub = pos[1];

  try {
    // ========================================================================
    // 1. inf login
    // ========================================================================
    if (cmd === "login") {
      if (opts.device) {
        const clientId = asString(opts["client-id"]) ?? "ngpu-cli";
        const codeRes = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/auth/device/code`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              client_id: clientId,
              scope: "openid profile email",
            }),
          },
        );
        const codeBody = await readJsonSafe(codeRes);
        if (!codeRes.ok) {
          throw new Error(
            `Device code request failed (${codeRes.status}): ${JSON.stringify(codeBody)}`,
          );
        }

        const deviceCode = String(codeBody.device_code ?? "");
        const userCode = String(codeBody.user_code ?? "");
        const verificationUri = String(
          codeBody.verification_uri ?? `${cfg.controlPlaneUrl}/device`,
        );
        const verificationUriComplete =
          typeof codeBody.verification_uri_complete === "string"
            ? codeBody.verification_uri_complete
            : undefined;
        const serverIntervalSec =
          typeof codeBody.interval === "number" && codeBody.interval > 0
            ? codeBody.interval
            : 5;
        const expiresInSec =
          typeof codeBody.expires_in === "number" && codeBody.expires_in > 0
            ? codeBody.expires_in
            : 600;

        if (!deviceCode || !userCode) {
          throw new Error("Control Plane returned an incomplete device code response.");
        }

        const displayUrl =
          verificationUriComplete ??
          (verificationUri.startsWith("http")
            ? `${verificationUri}?user_code=${encodeURIComponent(userCode)}`
            : `${cfg.controlPlaneUrl}${verificationUri}?user_code=${encodeURIComponent(userCode)}`);

        deps.stderr(
          `Approve this CLI session in your browser:\n  URL:  ${displayUrl}\n  Code: ${userCode}`,
        );

        if (deps.onDeviceCode) {
          await deps.onDeviceCode({
            deviceCode,
            userCode,
            verificationUri,
            verificationUriComplete,
            intervalSec: serverIntervalSec,
            expiresInSec,
          });
        }

        let pollMs =
          asInt(opts["poll-interval-ms"], "poll-interval-ms") ??
          serverIntervalSec * 1000;
        const timeoutMs =
          (asInt(opts["timeout-sec"], "timeout-sec") ?? expiresInSec) * 1000;
        const deadline = Date.now() + timeoutMs;

        let accessToken: string | undefined;
        while (Date.now() <= deadline) {
          await deps.sleepMs(pollMs);
          const tokRes = await deps.fetchImpl(
            `${cfg.controlPlaneUrl}/api/auth/device/token`,
            {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({
                grant_type: "urn:ietf:params:oauth:grant-type:device_code",
                device_code: deviceCode,
                client_id: clientId,
              }),
            },
          );
          const tokBody = await readJsonSafe(tokRes);
          if (tokRes.ok) {
            const candidate =
              tokRes.headers.get("set-auth-token") ??
              (typeof tokBody.access_token === "string"
                ? tokBody.access_token
                : typeof tokBody.token === "string"
                  ? tokBody.token
                  : undefined);
            if (candidate) {
              accessToken = candidate;
              break;
            }
          }

          const errCode = String(tokBody.error ?? "");
          if (
            errCode === "authorization_pending" ||
            errCode === "AUTHORIZATION_PENDING"
          ) {
            continue;
          }
          if (
            errCode === "slow_down" ||
            errCode === "POLLING_TOO_FREQUENTLY"
          ) {
            pollMs += 1000;
            continue;
          }
          throw new Error(
            `Device authorization failed (${tokRes.status}): ${JSON.stringify(tokBody)}`,
          );
        }

        if (!accessToken) {
          throw new Error("Timed out waiting for device code approval.");
        }

        const nextCfg: NgpuConfig = {
          ...cfg,
          token: accessToken,
        };
        const savedPath = await saveConfig(nextCfg, configOverride, deps.env);
        if (emitJson) {
          deps.stdout(
            JSON.stringify({
              authenticated: true,
              method: "device",
              controlPlaneUrl: nextCfg.controlPlaneUrl,
              gatewayUrl: nextCfg.gatewayUrl,
              configPath: savedPath,
            }),
          );
        } else {
          deps.stdout(`Authenticated via device flow. Saved config to ${savedPath}`);
        }
        return 0;
      }

      const email = asString(opts.email);
      const password = asString(opts.password);
      if (!email || !password) {
        throw new Error(
          "Provide `--email <addr> --password <pw>` or `--device` for `ngpu login`.",
        );
      }
      const forceSignUp = Boolean(opts["sign-up"]);
      const displayName = asString(opts.name) ?? (email.split("@")[0] || "Operator");

      let authRes: Response;
      if (forceSignUp) {
        authRes = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/auth/sign-up/email`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ name: displayName, email, password }),
          },
        );
      } else {
        authRes = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/auth/sign-in/email`,
          {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ email, password }),
          },
        );
        if (!authRes.ok && opts.name) {
          authRes = await deps.fetchImpl(
            `${cfg.controlPlaneUrl}/api/auth/sign-up/email`,
            {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ name: displayName, email, password }),
            },
          );
        }
      }

      const authBody = await readJsonSafe(authRes);
      if (!authRes.ok) {
        throw new Error(
          `Authentication failed (${authRes.status}): ${JSON.stringify(authBody)}`,
        );
      }

      const bearerToken =
        authRes.headers.get("set-auth-token") ??
        (typeof authBody.token === "string" ? authBody.token : undefined);
      if (!bearerToken) {
        throw new Error("Control Plane response did not include a session token.");
      }

      const nextCfg: NgpuConfig = {
        ...cfg,
        token: bearerToken,
        email,
      };
      const savedPath = await saveConfig(nextCfg, configOverride, deps.env);
      if (emitJson) {
        deps.stdout(
          JSON.stringify({
            authenticated: true,
            method: forceSignUp ? "sign-up" : "email",
            email,
            controlPlaneUrl: nextCfg.controlPlaneUrl,
            gatewayUrl: nextCfg.gatewayUrl,
            configPath: savedPath,
          }),
        );
      } else {
        deps.stdout(
          `Logged in as ${email} (${nextCfg.controlPlaneUrl}). Saved credentials to ${savedPath}`,
        );
      }
      return 0;
    }

    // ========================================================================
    // 2. inf providers [list|add]
    // ========================================================================
    if (cmd === "providers") {
      const action = sub ?? "list";
      if (action === "list") {
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/providers`);
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`GET /api/v1/providers failed (${res.status}): ${JSON.stringify(body)}`);
        }
        const providers = Array.isArray(body.providers)
          ? (body.providers as Array<Record<string, unknown>>)
          : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ providers }, null, 2));
        } else if (providers.length === 0) {
          deps.stdout("No compute providers registered.");
        } else {
          for (const p of providers) {
            deps.stdout(
              `${String(p.id)}\t${String(p.kind)}\t${String(p.region)}\tcreds=${Boolean(p.hasCredentials)}\t${String(p.name)}`,
            );
          }
        }
        return 0;
      }

      if (action === "add") {
        const token = requireToken(cfg);
        const id = asString(opts.id);
        const kind = asString(opts.kind);
        const name = asString(opts.name) ?? id;
        if (!id || !kind || !name) {
          throw new Error(
            "Usage: ngpu providers add --id <id> --kind <kind> [--name <displayName>]",
          );
        }

        const credentials: Record<string, string> = {};
        const credPairs: Array<[string, string | undefined]> = [
          ["apiKey", asString(opts["api-key"])],
          ["awsAccessKeyId", asString(opts["aws-access-key-id"])],
          ["awsSecretAccessKey", asString(opts["aws-secret-access-key"])],
          ["awsSessionToken", asString(opts["aws-session-token"])],
          ["s3EndpointUrl", asString(opts["s3-endpoint-url"])],
          ["s3Region", asString(opts["s3-region"])],
          ["s3AccessKeyId", asString(opts["s3-access-key-id"])],
          ["s3SecretAccessKey", asString(opts["s3-secret-access-key"])],
        ];
        for (const [field, value] of credPairs) {
          if (value) credentials[field] = value;
        }

        const payload: Record<string, unknown> = {
          id,
          name,
          kind,
          region: asString(opts.region) ?? (kind === "remote-node" ? "local" : "us-east-1"),
          ...(asString(opts["endpoint-url"])
            ? { endpointUrl: asString(opts["endpoint-url"]) }
            : {}),
          ...(asString(opts.org) ? { organizationId: asString(opts.org) } : {}),
          ...(Object.keys(credentials).length > 0 ? { credentials } : {}),
        };

        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/providers`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify(payload),
        });
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`POST /api/v1/providers failed (${res.status}): ${JSON.stringify(body)}`);
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Registered compute provider '${id}' (${kind}).`);
        }
        return 0;
      }

      throw new Error(`Unknown providers subcommand '${action}'. Expected 'list' or 'add'.`);
    }

    // ========================================================================
    // 3. inf models [list|push]
    // ========================================================================
    if (cmd === "models") {
      const action = sub ?? "list";
      if (action === "list") {
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/models`);
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`GET /api/v1/models failed (${res.status}): ${JSON.stringify(body)}`);
        }
        const models = Array.isArray(body.models)
          ? (body.models as Array<Record<string, unknown>>)
          : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ models }, null, 2));
        } else if (models.length === 0) {
          deps.stdout("No models registered.");
        } else {
          for (const m of models) {
            deps.stdout(
              `${String(m.id)}\t${String(m.engine)}\t${String(m.vramRequiredMb)}MiB\t${String(m.s3Uri)}`,
            );
          }
        }
        return 0;
      }

      if (action === "push") {
        const token = requireToken(cfg);
        const id = asString(opts.id);
        const s3Uri = asString(opts["s3-uri"]);
        const localFile = asString(opts.file);
        const skipSeed = Boolean(opts["skip-seed"]);

        if (!id || !s3Uri) {
          throw new Error(
            "Usage: ngpu models push --id <modelId> --s3-uri <s3://bucket/key> [--file <local.gguf> | --skip-seed]",
          );
        }
        if (!skipSeed && !localFile) {
          throw new Error(
            "Provide `--file <path>` to upload weights into S3/R2, or pass `--skip-seed` if weights are already uploaded.",
          );
        }

        if (!skipSeed && localFile) {
          const nodeAgentBin =
            asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
          const seedEnv: Record<string, string | undefined> = {
            ...deps.env,
            ...(asString(opts["s3-endpoint-url"])
              ? { AWS_ENDPOINT_URL: asString(opts["s3-endpoint-url"]) }
              : {}),
            ...(asString(opts["s3-region"])
              ? { AWS_REGION: asString(opts["s3-region"]) }
              : {}),
            ...(asString(opts["s3-access-key-id"])
              ? { AWS_ACCESS_KEY_ID: asString(opts["s3-access-key-id"]) }
              : {}),
            ...(asString(opts["s3-secret-access-key"])
              ? { AWS_SECRET_ACCESS_KEY: asString(opts["s3-secret-access-key"]) }
              : {}),
          };
          const exitCode = await deps.spawnCommand({
            cmd: [nodeAgentBin, "seed-s3", localFile, s3Uri],
            env: seedEnv,
          });
          if (exitCode !== 0) {
            throw new Error(
              `S3 weight upload (${nodeAgentBin} seed-s3) exited with code ${exitCode}`,
            );
          }
        }

        const displayName =
          asString(opts.name) ?? (localFile ? basename(localFile) : id);
        const hfRepo = asString(opts["hf-repo"]) ?? `local/${id}`;
        const format = asString(opts.format) ?? "gguf";
        const engine = asString(opts.engine) ?? "llama-server";
        const vramRequiredMb = asInt(opts["vram-mb"], "vram-mb") ?? 8192;
        const contextLength =
          asInt(opts["context-length"], "context-length") ?? 32768;

        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/models`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({
            id,
            displayName,
            hfRepo,
            s3Uri,
            format,
            engine,
            vramRequiredMb,
            engineConfig: {
              contextLength,
              toolCallGrammar: true,
              cacheReuseTokens: 256,
            },
          }),
        });
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`POST /api/v1/models failed (${res.status}): ${JSON.stringify(body)}`);
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Pushed and registered model '${id}' -> ${s3Uri}`);
        }
        return 0;
      }

      throw new Error(`Unknown models subcommand '${action}'. Expected 'list' or 'push'.`);
    }

    // ========================================================================
    // 4. inf deployments [list|create]
    // ========================================================================
    if (cmd === "deployments") {
      const action = sub ?? "list";
      if (action === "list") {
        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/deployments`,
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `GET /api/v1/deployments failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        const deployments = Array.isArray(body.deployments)
          ? (body.deployments as Array<Record<string, unknown>>)
          : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ deployments }, null, 2));
        } else if (deployments.length === 0) {
          deps.stdout("No deployments configured.");
        } else {
          for (const d of deployments) {
            const fallbacks = Array.isArray(d.fallbackProviderIds)
              ? (d.fallbackProviderIds as string[]).join(",")
              : "";
            deps.stdout(
              `${String(d.id)}\tmodel=${String(d.modelId)}\tprovider=${String(d.providerId)}${fallbacks ? `(+${fallbacks})` : ""}\treplicas=${String(d.minReplicas)}..${String(d.maxReplicas)}\tmaxConc=${String(d.maxConcurrentPerWorker ?? 4)}\tidle=${String(d.idleTimeoutSec)}s`,
            );
          }
        }
        return 0;
      }

      if (action === "create") {
        const token = requireToken(cfg);
        const modelId = asString(opts.model) ?? asString(opts["model-id"]);
        const providerId =
          asString(opts.provider) ?? asString(opts["provider-id"]);
        const id = asString(opts.id) ?? (modelId ? `dep-${modelId}` : undefined);
        if (!id || !modelId || !providerId) {
          throw new Error(
            "Usage: ngpu deployments create --model <modelId> --provider <providerId> [--id <deploymentId>] [--fallback-providers <id1,id2>]",
          );
        }

        const fallbackProviderIds = splitCsv(opts["fallback-providers"]);
        const instanceType = asString(opts["instance-type"]) ?? "g6e.xlarge";
        const minReplicas = asInt(opts["min-replicas"], "min-replicas") ?? 0;
        const maxReplicas = asInt(opts["max-replicas"], "max-replicas") ?? 2;
        const maxConcurrentPerWorker =
          asInt(opts["max-concurrent"], "max-concurrent") ??
          asInt(
            opts["max-concurrent-per-worker"],
            "max-concurrent-per-worker",
          ) ??
          4;
        const idleTimeoutSec =
          asInt(opts["idle-timeout"], "idle-timeout") ??
          asInt(opts["idle-timeout-sec"], "idle-timeout-sec") ??
          600;

        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/deployments`,
          {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${token}`,
            },
            body: JSON.stringify({
              id,
              modelId,
              providerId,
              fallbackProviderIds,
              instanceType,
              minReplicas,
              maxReplicas,
              maxConcurrentPerWorker,
              idleTimeoutSec,
            }),
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `POST /api/v1/deployments failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(
            `Created deployment '${id}' (${modelId} -> ${providerId}${fallbackProviderIds.length > 0 ? `, fallbacks: ${fallbackProviderIds.join(", ")}` : ""}).`,
          );
        }
        return 0;
      }

      throw new Error(
        `Unknown deployments subcommand '${action}'. Expected 'list' or 'create'.`,
      );
    }

    // ========================================================================
    // 5. inf keys [list|create|revoke]
    // ========================================================================
    if (cmd === "keys") {
      const action = sub ?? "list";
      const token = requireToken(cfg);

      if (action === "list") {
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/keys`, {
          headers: { Authorization: `Bearer ${token}` },
        });
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`GET /api/v1/keys failed (${res.status}): ${JSON.stringify(body)}`);
        }
        const keys = Array.isArray(body.keys)
          ? (body.keys as Array<Record<string, unknown>>)
          : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ keys }, null, 2));
        } else if (keys.length === 0) {
          deps.stdout("No API keys found.");
        } else {
          for (const k of keys) {
            const status = k.revokedAt ? "revoked" : "active";
            const allowed = Array.isArray(k.allowedModels)
              ? (k.allowedModels as string[]).join(",")
              : "*";
            deps.stdout(
              `${String(k.id)}\t${String(k.prefix)}...\t${status}\tmodels=${allowed}\t${String(k.name)}`,
            );
          }
        }
        return 0;
      }

      if (action === "create") {
        const name = asString(opts.name) ?? "harness-key";
        const allowedModels = splitCsv(opts.models);
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/keys`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({
            name,
            ...(allowedModels.length > 0 ? { allowedModels } : {}),
            ...(asString(opts.org) ? { organizationId: asString(opts.org) } : {}),
          }),
        });
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`POST /api/v1/keys failed (${res.status}): ${JSON.stringify(body)}`);
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Created API key (${String(body.id)}):\n${String(body.rawKey)}`);
        }
        return 0;
      }

      if (action === "revoke") {
        const keyId = pos[2] ?? asString(opts.id) ?? asString(opts["key-id"]);
        if (!keyId) {
          throw new Error("Usage: ngpu keys revoke <keyId>");
        }
        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/keys/${encodeURIComponent(keyId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${token}` },
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `DELETE /api/v1/keys/${keyId} failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Revoked API key '${keyId}'.`);
        }
        return 0;
      }

      throw new Error(
        `Unknown keys subcommand '${action}'. Expected 'list', 'create', or 'revoke'.`,
      );
    }

    // ========================================================================
    // 6. inf node join
    // ========================================================================
    if (cmd === "node") {
      if (sub !== "join") {
        throw new Error("Usage: ngpu node join [--gateway-url <url>] [--cluster-token <token>]");
      }
      const nodeAgentBin =
        asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
      const args = [nodeAgentBin, "standby", "--gateway-url", cfg.gatewayUrl];
      if (cfg.clusterToken) {
        args.push("--cluster-token", cfg.clusterToken);
      }
      const nodeId = asString(opts["node-id"]);
      if (nodeId) {
        args.push("--node-id", nodeId);
      }
      const vramMb = asInt(opts["vram-mb"], "vram-mb");
      if (vramMb !== undefined) {
        args.push("--vram-mb", String(vramMb));
      }
      if (opts.once) {
        args.push("--once");
      }

      const joinEnv: Record<string, string | undefined> = {
        ...deps.env,
        ...(asString(opts["cache-dir"])
          ? { WORKER_CACHE_DIR: asString(opts["cache-dir"]) }
          : {}),
      };
      return await deps.spawnCommand({ cmd: args, env: joinEnv });
    }

    // ========================================================================
    // 7. inf fleet
    // ========================================================================
    if (cmd === "fleet") {
      const headers: Record<string, string> = {};
      if (cfg.clusterToken) {
        headers["x-cluster-token"] = cfg.clusterToken;
      }
      const res = await deps.fetchImpl(`${cfg.gatewayUrl}/internal/fleet`, {
        headers,
      });
      const body = await readJsonSafe(res);
      if (!res.ok) {
        throw new Error(
          `GET ${cfg.gatewayUrl}/internal/fleet failed (${res.status}): ${JSON.stringify(body)}`,
        );
      }
      const workers = Array.isArray(body.workers)
        ? (body.workers as Array<Record<string, unknown>>)
        : [];
      const standbyNodes = Array.isArray(body.standbyNodes)
        ? (body.standbyNodes as Array<Record<string, unknown>>)
        : [];

      if (emitJson) {
        deps.stdout(JSON.stringify({ workers, standbyNodes }, null, 2));
      } else {
        deps.stdout(
          `Warm workers: ${workers.length} | Standby nodes: ${standbyNodes.length}`,
        );
        for (const w of workers) {
          deps.stdout(
            `  [worker]  ${String(w.workerId)} model=${String(w.modelId)} inFlight=${String(w.inFlight)} idleMs=${String(w.idleMs)} url=${String(w.inferenceBaseUrl)}`,
          );
        }
        for (const n of standbyNodes) {
          deps.stdout(
            `  [standby] ${String(n.nodeId)} host=${String(n.hostname)} vram=${String(n.vramMb)}MiB busy=${Boolean(n.busy)}`,
          );
        }
      }
      return 0;
    }

    // ========================================================================
    // 8. inf usage
    // ========================================================================
    if (cmd === "usage") {
      const params = new URLSearchParams();
      const modelFilter = asString(opts.model) ?? asString(opts["model-id"]);
      const keyFilter = asString(opts["key-id"]);
      const limit = asInt(opts.limit, "limit");
      if (modelFilter) params.set("modelId", modelFilter);
      if (keyFilter) params.set("apiKeyId", keyFilter);
      if (limit !== undefined) params.set("limit", String(limit));

      const qs = params.toString();
      const res = await deps.fetchImpl(
        `${cfg.controlPlaneUrl}/api/v1/usage${qs ? `?${qs}` : ""}`,
      );
      const body = await readJsonSafe(res);
      if (!res.ok) {
        throw new Error(`GET /api/v1/usage failed (${res.status}): ${JSON.stringify(body)}`);
      }
      const usage = Array.isArray(body.usage)
        ? (body.usage as Array<Record<string, unknown>>)
        : [];

      let promptTokens = 0;
      let completionTokens = 0;
      let ttftSum = 0;
      let ttftCount = 0;
      for (const row of usage) {
        promptTokens += Number(row.promptTokens ?? 0);
        completionTokens += Number(row.completionTokens ?? 0);
        if (typeof row.ttftMs === "number" && row.ttftMs >= 0) {
          ttftSum += row.ttftMs;
          ttftCount += 1;
        }
      }
      const avgTtftMs = ttftCount > 0 ? Math.round(ttftSum / ttftCount) : null;

      if (emitJson) {
        deps.stdout(
          JSON.stringify(
            {
              events: usage.length,
              promptTokens,
              completionTokens,
              avgTtftMs,
              usage,
            },
            null,
            2,
          ),
        );
      } else {
        deps.stdout(
          `Events: ${usage.length} | Prompt tokens: ${promptTokens} | Completion tokens: ${completionTokens} | Avg TTFT: ${avgTtftMs !== null ? `${avgTtftMs}ms` : "n/a"}`,
        );
      }
      return 0;
    }

    if (cmd === "config") {
      const path = resolveConfigPath(configOverride, deps.env);
      if (emitJson) {
        deps.stdout(
          JSON.stringify({
            configPath: path,
            controlPlaneUrl: cfg.controlPlaneUrl,
            gatewayUrl: cfg.gatewayUrl,
            authenticated: Boolean(cfg.token),
            hasClusterToken: Boolean(cfg.clusterToken),
            email: cfg.email ?? null,
          }),
        );
      } else {
        deps.stdout(
          `Config: ${path}\nControl Plane: ${cfg.controlPlaneUrl}\nGateway: ${cfg.gatewayUrl}\nAuthenticated: ${Boolean(cfg.token)}`,
        );
      }
      return 0;
    }

    throw new Error(`Unknown command '${cmd}'. Run 'ngpu --help' for usage.`);
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    deps.stderr(`Error: ${msg}`);
    return 1;
  }
}

if (import.meta.main) {
  const code = await runNgpuCli(process.argv.slice(2));
  process.exit(code);
}
