#!/usr/bin/env bun
import { spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { constants as osConstants } from "node:os";
import { basename } from "node:path";
import { parseArgs } from "node:util";
import { compareScorecards, loadScorecardFile } from "../../bench/src/compare.ts";
import { type NgpuConfig, loadConfig, resolveConfigPath, saveConfig } from "./config.ts";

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

// Uses node:child_process rather than Bun.spawn so the published bundle runs on
// Node as well as Bun. Resolves to the child's exit code, or 128 + the signal
// number when a signal ended it, as a shell reports it.
export async function defaultSpawnCommand(req: SpawnCommandRequest): Promise<number> {
  const [file, ...args] = req.cmd;
  if (!file) {
    throw new Error("spawnCommand needs a command to run");
  }
  const cleanEnv: Record<string, string> = {};
  for (const [k, v] of Object.entries(req.env)) {
    if (typeof v === "string") {
      cleanEnv[k] = v;
    }
  }
  const proc = spawn(file, args, { env: cleanEnv, stdio: "inherit" });
  const exited = new Promise<number>((resolve, reject) => {
    proc.once("error", reject);
    proc.once("exit", (code, signal) => {
      if (code !== null) {
        resolve(code);
      } else {
        resolve(128 + (signal ? (osConstants.signals[signal] ?? 0) : 0));
      }
    });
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
    return await exited;
  } finally {
    process.off("SIGTERM", forwardSigterm);
    process.off("SIGINT", forwardSigint);
  }
}

/**
 * Node's `fetch` marks every request with `Sec-Fetch-Mode`, as browsers do. The Control Plane then
 * takes a login for one from a web page, and refuses it unless an `Origin` says which. Bun marks
 * nothing, so there a login also works at another address than the Control Plane's own.
 */
function loginHeaders(controlPlaneUrl: string): Record<string, string> {
  const json = { "Content-Type": "application/json" };
  return process.versions.bun ? json : { ...json, Origin: new URL(controlPlaneUrl).origin };
}

/** What the Control Plane says about a refused login, and what to do about a wrong address. */
function refusal(body: Record<string, unknown>): string {
  const hint =
    body.code === "INVALID_ORIGIN"
      ? ". Log in with the address that the Control Plane has as BETTER_AUTH_URL"
      : "";
  return `${JSON.stringify(body)}${hint}`;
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
    "  ngpu models push --id <id> --s3-uri <s3://bucket/key> [--engine <llama-server|mistral-rs|mlx|splash>] [--file <path_or_dir> | --skip-seed] [--spec-type <mode>] [--extra-arg <arg>] [options]",
    "  ngpu models update <modelId> [--context-length <n>] [--vram-mb <n>] [--spec-type <mode> | --clear-spec] [--extra-arg <arg> | --clear-extra-args] [options]",
    "  ngpu models delete <modelId> [--json]",
    "  ngpu adapters list [--base-model <modelId>] [--json]",
    "  ngpu adapters push --id <id> --s3-uri <s3://bucket/key> [--base-model <modelId>] [--file <lora.gguf> | --skip-seed] [options]",
    "  ngpu adapters delete <adapterId> [--json]",
    "  ngpu deployments list [--json]",
    "  ngpu deployments create --id <id> --model <modelId> --provider <providerId> [--fallback-providers <id1,id2>] [--instance-type <type> [--fallback-instance-types <type1,type2>]] [--adapters <id[:scale],...>] [options]",
    "  ngpu deployments delete <deploymentId> [--json]",
    "  ngpu adapt quantize --base-model <modelId> --dataset <uri_or_path> --output-s3-uri <s3://bucket/key> --target-quant <Q4_K_M> [options]",
    "  ngpu adapt finetune --base-model <modelId> --dataset <uri_or_path> --output-s3-uri <s3://bucket/key> [--epochs <n>] [options]",
    "  ngpu adapt jobs [--status <status>] [--base-model <modelId>] [--json]",
    "  ngpu adapt gate --baseline <scorecard.json> --candidate <scorecard.json> [--job-id <id>] [--max-regression-pct <n>] [--json]",
    "  ngpu keys list [--json]",
    "  ngpu keys create [--name <label>] [--models <id1,id2>] [--provider <providerId>] [--json]",
    "  ngpu keys revoke <keyId> [--json]",
    "  ngpu node join [--gateway-url <url>] [--cluster-token <token>] [--node-id <id>] [--vram-mb <mb>] [--peer-addr <ip>] [--rdma-device <iface>] [--once]",
    "  ngpu fleet [--json]",
    "  ngpu usage [--model <modelId>] [--provider <providerId>] [--engine <kind>] [--key-id <apiKeyId>] [--limit <n>] [--json]",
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
  return typeof val === "string" && val.trim().length > 0 ? val.trim() : undefined;
}

function asInt(val: string | boolean | undefined, flagName: string): number | undefined {
  const str = asString(val);
  if (str === undefined) return undefined;
  const n = Number.parseInt(str, 10);
  if (!Number.isFinite(n)) {
    throw new Error(`Expected integer for --${flagName}, received '${str}'`);
  }
  return n;
}

function asFloat(val: string | boolean | undefined, flagName: string): number | undefined {
  const str = asString(val);
  if (str === undefined) return undefined;
  const n = Number(str);
  if (!Number.isFinite(n)) {
    throw new Error(`Expected number for --${flagName}, received '${str}'`);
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

function parseAdapterBindings(
  val: string | boolean | undefined,
): Array<{ id: string; scale?: number }> {
  const entries = splitCsv(val);
  return entries.map((entry) => {
    const colonIdx = entry.indexOf(":");
    if (colonIdx === -1) {
      return { id: entry };
    }
    const id = entry.slice(0, colonIdx).trim();
    const rawScale = entry.slice(colonIdx + 1).trim();
    if (!id) {
      throw new Error(`Invalid --adapters binding '${entry}'`);
    }
    if (!rawScale) {
      return { id };
    }
    const scale = Number(rawScale);
    if (!Number.isFinite(scale) || scale <= 0) {
      throw new Error(`Expected positive scale in --adapters binding '${entry}'`);
    }
    return { id, scale };
  });
}

function buildS3SpawnEnv(
  baseEnv: Record<string, string | undefined>,
  opts: Record<string, string | boolean | undefined>,
): Record<string, string | undefined> {
  return {
    ...baseEnv,
    ...(asString(opts["s3-endpoint-url"])
      ? { AWS_ENDPOINT_URL: asString(opts["s3-endpoint-url"]) }
      : {}),
    ...(asString(opts["s3-region"]) ? { AWS_REGION: asString(opts["s3-region"]) } : {}),
    ...(asString(opts["s3-access-key-id"])
      ? { AWS_ACCESS_KEY_ID: asString(opts["s3-access-key-id"]) }
      : {}),
    ...(asString(opts["s3-secret-access-key"])
      ? { AWS_SECRET_ACCESS_KEY: asString(opts["s3-secret-access-key"]) }
      : {}),
    ...(asString(opts["cache-dir"]) ? { WORKER_CACHE_DIR: asString(opts["cache-dir"]) } : {}),
  };
}

/** Shows each character that a terminal obeys instead of printing by its number, such as `U+001B`. */
function printable(line: string): string {
  return line.replace(
    /[\p{Cc}\p{Bidi_Control}\u2028\u2029]/gu,
    (char) => `U+${char.codePointAt(0)!.toString(16).toUpperCase().padStart(4, "0")}`,
  );
}

/** Rounds a time span down to its largest unit, such as `40s`, `12m`, `3h` or `2d`. */
function roughly(ms: number): string {
  const units = [
    ["d", 86_400_000],
    ["h", 3_600_000],
    ["m", 60_000],
  ] as const;
  const [unit, length] = units.find(([, length]) => ms >= length) ?? (["s", 1000] as const);
  return `${Math.floor(ms / length)}${unit}`;
}

/** The first choice and what comes after it, such as `mac-pool(+runpod-prod,aws-prod)`. */
function withFallbacks(first: unknown, fallbacks: unknown): string {
  const others = Array.isArray(fallbacks) ? fallbacks.join(",") : "";
  return `${String(first)}${others ? `(+${others})` : ""}`;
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
    throw new Error("Not authenticated. Run `ngpu login` first or pass `--token <bearer>`.");
  }
  return cfg.token;
}

function extractExtraArgs(argv: string[]): { extraArgs: string[]; remainingArgv: string[] } {
  const extraArgs: string[] = [];
  const remainingArgv: string[] = [];
  for (let i = 0; i < argv.length; i += 1) {
    const token = argv[i]!;
    if (token === "--") {
      remainingArgv.push(...argv.slice(i));
      break;
    }
    if (token === "--extra-arg") {
      if (i + 1 >= argv.length) {
        throw new Error("Expected argument value after --extra-arg");
      }
      extraArgs.push(argv[i + 1]!);
      i += 1;
      continue;
    }
    if (token.startsWith("--extra-arg=")) {
      extraArgs.push(token.slice("--extra-arg=".length));
      continue;
    }
    remainingArgv.push(token);
  }
  return { extraArgs, remainingArgv };
}

function buildSpeculativeDecodingFromOpts(
  opts: Record<string, string | boolean | undefined>,
): Record<string, unknown> | undefined {
  const specType = asString(opts["spec-type"]);
  if (!specType) {
    return undefined;
  }
  const nMin =
    asInt(opts["spec-ngram-min"], "spec-ngram-min") ??
    asInt(opts["spec-draft-min"], "spec-draft-min");
  const nMax =
    asInt(opts["spec-ngram-max"], "spec-ngram-max") ??
    asInt(opts["spec-draft-max"], "spec-draft-max");
  const nMatch = asInt(opts["spec-ngram-match"], "spec-ngram-match");
  const draftModelS3Uri = asString(opts["spec-draft-s3-uri"]);
  const draftSampling = asString(opts["spec-draft-sampling"]);
  return {
    mode: specType,
    ...(nMin !== undefined ? { nMin } : {}),
    ...(nMax !== undefined ? { nMax } : {}),
    ...(nMatch !== undefined ? { nMatch } : {}),
    ...(draftModelS3Uri ? { draftModelS3Uri } : {}),
    ...(draftSampling ? { draftSampling } : {}),
  };
}

export async function runNgpuCli(
  argv: string[],
  customDeps: Partial<CliDeps> = {},
): Promise<number> {
  const deps: CliDeps = { ...createDefaultDeps(), ...customDeps };

  let extraArgs: string[] = [];
  let filteredArgv = argv;
  try {
    const extracted = extractExtraArgs(argv);
    extraArgs = extracted.extraArgs;
    filteredArgv = extracted.remainingArgv;
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    deps.stderr(`Error: ${msg}`);
    return 1;
  }

  const parsed = parseArgs({
    args: filteredArgv,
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
      // models & speculative decoding
      file: { type: "string" },
      "s3-uri": { type: "string" },
      "hf-repo": { type: "string" },
      format: { type: "string" },
      engine: { type: "string" },
      "vram-mb": { type: "string" },
      "context-length": { type: "string" },
      "cache-reuse-tokens": { type: "string" },
      "skip-seed": { type: "boolean" },
      "node-agent-bin": { type: "string" },
      "spec-type": { type: "string" },
      "spec-ngram-min": { type: "string" },
      "spec-ngram-max": { type: "string" },
      "spec-ngram-match": { type: "string" },
      "spec-draft-s3-uri": { type: "string" },
      "spec-draft-file": { type: "string" },
      "spec-draft-max": { type: "string" },
      "spec-draft-min": { type: "string" },
      "spec-draft-sampling": { type: "string" },
      "clear-spec": { type: "boolean" },
      "clear-extra-args": { type: "boolean" },
      // adapters & deployments
      "base-model": { type: "string" },
      "base-model-id": { type: "string" },
      "default-scale": { type: "string" },
      adapters: { type: "string" },
      model: { type: "string" },
      "model-id": { type: "string" },
      provider: { type: "string" },
      "provider-id": { type: "string" },
      "fallback-providers": { type: "string" },
      "instance-type": { type: "string" },
      "fallback-instance-types": { type: "string" },
      "min-replicas": { type: "string" },
      "max-replicas": { type: "string" },
      "max-concurrent": { type: "string" },
      "max-concurrent-per-worker": { type: "string" },
      "idle-timeout": { type: "string" },
      "idle-timeout-sec": { type: "string" },
      // adapt jobs & promotion gate
      "base-s3-uri": { type: "string" },
      dataset: { type: "string" },
      "dataset-s3-uri": { type: "string" },
      "output-s3-uri": { type: "string" },
      "target-quant": { type: "string" },
      quant: { type: "string" },
      chunks: { type: "string" },
      "allow-requantize": { type: "boolean" },
      epochs: { type: "string" },
      "learning-rate": { type: "string" },
      lr: { type: "string" },
      "register-model": { type: "string" },
      status: { type: "string" },
      "job-id": { type: "string" },
      baseline: { type: "string" },
      candidate: { type: "string" },
      "max-regression-pct": { type: "string" },
      // keys & usage
      models: { type: "string" },
      org: { type: "string" },
      "key-id": { type: "string" },
      limit: { type: "string" },
      // node join
      "node-id": { type: "string" },
      "peer-addr": { type: "string" },
      "rdma-device": { type: "string" },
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
    controlPlaneUrl: (asString(opts["control-plane-url"]) ?? storedCfg.controlPlaneUrl).replace(
      /\/+$/,
      "",
    ),
    gatewayUrl: (asString(opts["gateway-url"]) ?? storedCfg.gatewayUrl).replace(/\/+$/, ""),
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
        const codeRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/auth/device/code`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            client_id: clientId,
            scope: "openid profile email",
          }),
        });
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
          typeof codeBody.interval === "number" && codeBody.interval > 0 ? codeBody.interval : 5;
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
          asInt(opts["poll-interval-ms"], "poll-interval-ms") ?? serverIntervalSec * 1000;
        const timeoutMs = (asInt(opts["timeout-sec"], "timeout-sec") ?? expiresInSec) * 1000;
        const deadline = Date.now() + timeoutMs;

        let accessToken: string | undefined;
        while (Date.now() <= deadline) {
          await deps.sleepMs(pollMs);
          const tokRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/auth/device/token`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              grant_type: "urn:ietf:params:oauth:grant-type:device_code",
              device_code: deviceCode,
              client_id: clientId,
            }),
          });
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
          if (errCode === "authorization_pending" || errCode === "AUTHORIZATION_PENDING") {
            continue;
          }
          if (errCode === "slow_down" || errCode === "POLLING_TOO_FREQUENTLY") {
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
        throw new Error("Provide `--email <addr> --password <pw>` or `--device` for `ngpu login`.");
      }
      const forceSignUp = Boolean(opts["sign-up"]);
      const displayName = asString(opts.name) ?? (email.split("@")[0] || "Operator");

      let authRes: Response;
      if (forceSignUp) {
        authRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/auth/sign-up/email`, {
          method: "POST",
          headers: loginHeaders(cfg.controlPlaneUrl),
          body: JSON.stringify({ name: displayName, email, password }),
        });
      } else {
        authRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/auth/sign-in/email`, {
          method: "POST",
          headers: loginHeaders(cfg.controlPlaneUrl),
          body: JSON.stringify({ email, password }),
        });
        if (!authRes.ok && opts.name) {
          const signUpRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/auth/sign-up/email`, {
            method: "POST",
            headers: loginHeaders(cfg.controlPlaneUrl),
            body: JSON.stringify({ name: displayName, email, password }),
          });
          if (!signUpRes.ok) {
            // The password may be mistyped or the account may be missing: only both answers tell.
            const signInBody = refusal(await readJsonSafe(authRes));
            const signUpBody = refusal(await readJsonSafe(signUpRes));
            throw new Error(
              `Authentication failed (${authRes.status}): ${signInBody}. Signing up failed too (${signUpRes.status}): ${signUpBody}`,
            );
          }
          authRes = signUpRes;
        }
      }

      const authBody = await readJsonSafe(authRes);
      if (!authRes.ok) {
        throw new Error(`Authentication failed (${authRes.status}): ${refusal(authBody)}`);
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
            "Usage: ngpu models push --id <modelId> --s3-uri <s3://bucket/key> [--file <path_or_dir> | --skip-seed]",
          );
        }
        if (!skipSeed && !localFile) {
          throw new Error(
            "Provide `--file <path_or_dir>` to upload weights into S3/R2, or pass `--skip-seed` if weights are already uploaded.",
          );
        }

        if (!skipSeed && localFile) {
          const nodeAgentBin = asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
          const seedEnv = buildS3SpawnEnv(deps.env, opts);
          const exitCode = await deps.spawnCommand({
            cmd: [nodeAgentBin, "seed-s3", localFile, s3Uri],
            env: seedEnv,
          });
          if (exitCode !== 0) {
            throw new Error(
              `S3 weight upload (${nodeAgentBin} seed-s3) exited with code ${exitCode}`,
            );
          }

          const draftFile = asString(opts["spec-draft-file"]);
          const draftS3 = asString(opts["spec-draft-s3-uri"]);
          if (draftFile && draftS3) {
            const draftExit = await deps.spawnCommand({
              cmd: [nodeAgentBin, "seed-s3", draftFile, draftS3],
              env: seedEnv,
            });
            if (draftExit !== 0) {
              throw new Error(
                `Draft model S3 upload (${nodeAgentBin} seed-s3) exited with code ${draftExit}`,
              );
            }
          }
        }

        const normalizedLocal = localFile ? localFile.replace(/\/+$/, "") : undefined;
        const displayName =
          asString(opts.name) ?? (normalizedLocal ? basename(normalizedLocal) || id : id);
        const hfRepo = asString(opts["hf-repo"]) ?? `local/${id}`;
        const engine = asString(opts.engine) ?? "llama-server";
        const format = asString(opts.format) ?? (engine === "mlx" ? "safetensors" : "gguf");
        const vramRequiredMb = asInt(opts["vram-mb"], "vram-mb") ?? 8192;
        const contextLength = asInt(opts["context-length"], "context-length") ?? 32768;
        const cacheReuseTokens = asInt(opts["cache-reuse-tokens"], "cache-reuse-tokens") ?? 256;
        const speculativeDecoding = buildSpeculativeDecodingFromOpts(opts);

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
              cacheReuseTokens,
              ...(speculativeDecoding ? { speculativeDecoding } : {}),
              ...(extraArgs.length > 0 ? { extraArgs } : {}),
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

      if (action === "update") {
        const token = requireToken(cfg);
        const modelId = pos[2] ?? asString(opts.id);
        if (!modelId) {
          throw new Error("Usage: ngpu models update <modelId> [options]");
        }

        const localFile = asString(opts.file);
        const s3Uri = asString(opts["s3-uri"]);
        const draftFile = asString(opts["spec-draft-file"]);
        const draftS3 = asString(opts["spec-draft-s3-uri"]);
        const skipSeed = Boolean(opts["skip-seed"]);

        if (!skipSeed && (localFile || draftFile)) {
          const nodeAgentBin = asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
          const seedEnv = buildS3SpawnEnv(deps.env, opts);
          if (localFile) {
            if (!s3Uri) {
              throw new Error(
                "Provide `--s3-uri <s3://bucket/key>` when uploading `--file` during `ngpu models update`.",
              );
            }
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
          if (draftFile) {
            if (!draftS3) {
              throw new Error(
                "Provide `--spec-draft-s3-uri <s3://bucket/key>` when uploading `--spec-draft-file`.",
              );
            }
            const draftExit = await deps.spawnCommand({
              cmd: [nodeAgentBin, "seed-s3", draftFile, draftS3],
              env: seedEnv,
            });
            if (draftExit !== 0) {
              throw new Error(
                `Draft model S3 upload (${nodeAgentBin} seed-s3) exited with code ${draftExit}`,
              );
            }
          }
        }

        const displayName = asString(opts.name);
        const hfRepo = asString(opts["hf-repo"]);
        const format = asString(opts.format);
        const engine = asString(opts.engine);
        const vramRequiredMb = asInt(opts["vram-mb"], "vram-mb");
        const contextLength = asInt(opts["context-length"], "context-length");
        const cacheReuseTokens = asInt(opts["cache-reuse-tokens"], "cache-reuse-tokens");
        const clearSpec = Boolean(opts["clear-spec"]);
        const clearExtraArgs = Boolean(opts["clear-extra-args"]);
        const speculativeDecoding = buildSpeculativeDecodingFromOpts(opts);

        const engineConfigPatch: Record<string, unknown> = {
          ...(contextLength !== undefined ? { contextLength } : {}),
          ...(cacheReuseTokens !== undefined ? { cacheReuseTokens } : {}),
          ...(clearSpec
            ? { speculativeDecoding: null }
            : speculativeDecoding
              ? { speculativeDecoding }
              : {}),
          ...(clearExtraArgs ? { extraArgs: null } : extraArgs.length > 0 ? { extraArgs } : {}),
        };

        const patchPayload: Record<string, unknown> = {
          ...(displayName !== undefined ? { displayName } : {}),
          ...(hfRepo !== undefined ? { hfRepo } : {}),
          ...(s3Uri !== undefined ? { s3Uri } : {}),
          ...(format !== undefined ? { format } : {}),
          ...(engine !== undefined ? { engine } : {}),
          ...(vramRequiredMb !== undefined ? { vramRequiredMb } : {}),
          ...(Object.keys(engineConfigPatch).length > 0 ? { engineConfig: engineConfigPatch } : {}),
        };

        if (Object.keys(patchPayload).length === 0) {
          throw new Error(
            "Provide at least one field to update (for example, --context-length, --vram-mb, --spec-type, --clear-spec, --extra-arg, --clear-extra-args, --s3-uri, or --engine).",
          );
        }

        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/models/${encodeURIComponent(modelId)}`,
          {
            method: "PATCH",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${token}`,
            },
            body: JSON.stringify(patchPayload),
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `PATCH /api/v1/models/${modelId} failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Updated model '${modelId}'.`);
        }
        return 0;
      }

      if (action === "delete") {
        const token = requireToken(cfg);
        const modelId = pos[2] ?? asString(opts.id);
        if (!modelId) {
          throw new Error("Usage: ngpu models delete <modelId>");
        }
        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/models/${encodeURIComponent(modelId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${token}` },
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `DELETE /api/v1/models/${modelId} failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Deleted model '${modelId}'.`);
        }
        return 0;
      }

      throw new Error(
        `Unknown models subcommand '${action}'. Expected 'list', 'push', 'update', or 'delete'.`,
      );
    }

    // ========================================================================
    // 3b. ngpu adapters [list|push|delete]
    // ========================================================================
    if (cmd === "adapters") {
      const action = sub ?? "list";

      if (action === "list") {
        const baseModelId = asString(opts["base-model"]) ?? asString(opts["base-model-id"]);
        const qs = baseModelId ? `?baseModelId=${encodeURIComponent(baseModelId)}` : "";
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/adapters${qs}`);
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`GET /api/v1/adapters failed (${res.status}): ${JSON.stringify(body)}`);
        }
        const adapters = Array.isArray(body.adapters)
          ? (body.adapters as Array<Record<string, unknown>>)
          : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ adapters }, null, 2));
        } else if (adapters.length === 0) {
          deps.stdout("No LoRA adapters registered.");
        } else {
          for (const a of adapters) {
            deps.stdout(
              `${String(a.id)}\tbase=${String(a.baseModelId ?? "*")}\tscale=${String(a.defaultScale ?? 1)}\t${String(a.s3Uri)}`,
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
        const baseModelId = asString(opts["base-model"]) ?? asString(opts["base-model-id"]);
        const defaultScale = asFloat(opts["default-scale"], "default-scale") ?? 1.0;

        if (!id || !s3Uri) {
          throw new Error(
            "Usage: ngpu adapters push --id <adapterId> --s3-uri <s3://bucket/key> [--base-model <modelId>] [--file <lora.gguf> | --skip-seed]",
          );
        }
        if (!skipSeed && !localFile) {
          throw new Error(
            "Provide `--file <path>` to upload LoRA weights into S3/R2, or pass `--skip-seed` if already uploaded.",
          );
        }

        if (!skipSeed && localFile) {
          const nodeAgentBin = asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
          const seedEnv = buildS3SpawnEnv(deps.env, opts);
          const exitCode = await deps.spawnCommand({
            cmd: [nodeAgentBin, "seed-s3", localFile, s3Uri],
            env: seedEnv,
          });
          if (exitCode !== 0) {
            throw new Error(
              `LoRA S3 upload (${nodeAgentBin} seed-s3) exited with code ${exitCode}`,
            );
          }
        }

        const name = asString(opts.name) ?? (localFile ? basename(localFile) : id);
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/adapters`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({
            id,
            name,
            ...(baseModelId ? { baseModelId } : {}),
            s3Uri,
            defaultScale,
          }),
        });
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`POST /api/v1/adapters failed (${res.status}): ${JSON.stringify(body)}`);
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Pushed and registered LoRA adapter '${id}' -> ${s3Uri}`);
        }
        return 0;
      }

      if (action === "delete") {
        const token = requireToken(cfg);
        const adapterId = pos[2] ?? asString(opts.id);
        if (!adapterId) {
          throw new Error("Usage: ngpu adapters delete <adapterId>");
        }
        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/adapters/${encodeURIComponent(adapterId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${token}` },
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `DELETE /api/v1/adapters/${adapterId} failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Deleted LoRA adapter '${adapterId}'.`);
        }
        return 0;
      }

      throw new Error(
        `Unknown adapters subcommand '${action}'. Expected 'list', 'push', or 'delete'.`,
      );
    }

    // ========================================================================
    // 4. inf deployments [list|create]
    // ========================================================================
    if (cmd === "deployments") {
      const action = sub ?? "list";
      if (action === "list") {
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/deployments`);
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
            deps.stdout(
              `${String(d.id)}\tmodel=${String(d.modelId)}\tprovider=${withFallbacks(d.providerId, d.fallbackProviderIds)}\tinstanceType=${withFallbacks(d.instanceType, d.fallbackInstanceTypes)}\treplicas=${String(d.minReplicas)}..${String(d.maxReplicas)}\tmaxConc=${String(d.maxConcurrentPerWorker ?? 4)}\tidle=${String(d.idleTimeoutSec)}s`,
            );
          }
        }
        return 0;
      }

      if (action === "create") {
        const token = requireToken(cfg);
        const modelId = asString(opts.model) ?? asString(opts["model-id"]);
        const providerId = asString(opts.provider) ?? asString(opts["provider-id"]);
        const id = asString(opts.id) ?? (modelId ? `dep-${modelId}` : undefined);
        if (!id || !modelId || !providerId) {
          throw new Error(
            "Usage: ngpu deployments create --model <modelId> --provider <providerId> [--id <deploymentId>] [--fallback-providers <id1,id2>]",
          );
        }

        const fallbackProviderIds = splitCsv(opts["fallback-providers"]);
        const loraAdapters = parseAdapterBindings(opts.adapters);
        const firstInstanceType = asString(opts["instance-type"]);
        const fallbackInstanceTypes = splitCsv(opts["fallback-instance-types"]);
        if (fallbackInstanceTypes.length > 0 && !firstInstanceType) {
          throw new Error(
            "--fallback-instance-types needs --instance-type, which names the type to try first",
          );
        }
        const instanceType = firstInstanceType ?? "g6e.xlarge";
        const minReplicas = asInt(opts["min-replicas"], "min-replicas") ?? 0;
        const maxReplicas = asInt(opts["max-replicas"], "max-replicas") ?? 2;
        const maxConcurrentPerWorker =
          asInt(opts["max-concurrent"], "max-concurrent") ??
          asInt(opts["max-concurrent-per-worker"], "max-concurrent-per-worker") ??
          4;
        const idleTimeoutSec =
          asInt(opts["idle-timeout"], "idle-timeout") ??
          asInt(opts["idle-timeout-sec"], "idle-timeout-sec") ??
          600;

        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/deployments`, {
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
            ...(loraAdapters.length > 0 ? { loraAdapters } : {}),
            instanceType,
            fallbackInstanceTypes,
            minReplicas,
            maxReplicas,
            maxConcurrentPerWorker,
            idleTimeoutSec,
          }),
        });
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

      if (action === "delete") {
        const token = requireToken(cfg);
        const deploymentId = pos[2] ?? asString(opts.id);
        if (!deploymentId) {
          throw new Error("Usage: ngpu deployments delete <deploymentId>");
        }
        const res = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/deployments/${encodeURIComponent(deploymentId)}`,
          {
            method: "DELETE",
            headers: { Authorization: `Bearer ${token}` },
          },
        );
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(
            `DELETE /api/v1/deployments/${deploymentId} failed (${res.status}): ${JSON.stringify(body)}`,
          );
        }
        if (emitJson) {
          deps.stdout(JSON.stringify(body));
        } else {
          deps.stdout(`Deleted deployment '${deploymentId}'.`);
        }
        return 0;
      }

      throw new Error(
        `Unknown deployments subcommand '${action}'. Expected 'list', 'create', or 'delete'.`,
      );
    }

    // ========================================================================
    // 4b. ngpu adapt [quantize|finetune|jobs|gate]
    // ========================================================================
    if (cmd === "adapt") {
      const action = sub ?? "jobs";

      if (action === "jobs") {
        const params = new URLSearchParams();
        const statusFilter = asString(opts.status);
        const baseModelFilter = asString(opts["base-model"]) ?? asString(opts["base-model-id"]);
        const limit = asInt(opts.limit, "limit");
        if (statusFilter) params.set("status", statusFilter);
        if (baseModelFilter) params.set("baseModelId", baseModelFilter);
        if (limit !== undefined) params.set("limit", String(limit));

        const qs = params.toString();
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/jobs${qs ? `?${qs}` : ""}`);
        const body = await readJsonSafe(res);
        if (!res.ok) {
          throw new Error(`GET /api/v1/jobs failed (${res.status}): ${JSON.stringify(body)}`);
        }
        const jobs = Array.isArray(body.jobs) ? (body.jobs as Array<Record<string, unknown>>) : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ jobs }, null, 2));
        } else if (jobs.length === 0) {
          deps.stdout("No adaptation jobs found.");
        } else {
          for (const j of jobs) {
            deps.stdout(
              `${String(j.id)}\t${String(j.kind)}\tstatus=${String(j.status)}\tbase=${String(j.baseModelId ?? j.baseS3Uri)}\tout=${String(j.outputS3Uri)}`,
            );
          }
        }
        return 0;
      }

      if (action === "quantize" || action === "finetune") {
        const token = requireToken(cfg);
        const kind = action === "quantize" ? "imatrix-quantize" : "finetune";
        const baseModelId = asString(opts["base-model"]) ?? asString(opts["base-model-id"]);
        const baseS3Uri = asString(opts["base-s3-uri"]);
        const datasetInput = asString(opts.dataset);
        const datasetS3Target = asString(opts["dataset-s3-uri"]);
        const outputS3Uri = asString(opts["output-s3-uri"]);
        const targetQuant = asString(opts["target-quant"]) ?? asString(opts.quant);

        if ((!baseModelId && !baseS3Uri) || !datasetInput || !outputS3Uri) {
          throw new Error(
            `Usage: ngpu adapt ${action} --base-model <modelId> --dataset <uri_or_path> --output-s3-uri <s3://bucket/key>${action === "quantize" ? " --target-quant <Q4_K_M>" : ""}`,
          );
        }
        if (action === "quantize" && !targetQuant) {
          throw new Error(
            "Provide `--target-quant <type>` (e.g. Q4_K_M, Q4_0) for `ngpu adapt quantize`.",
          );
        }

        const nodeAgentBin = asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
        const jobEnv = buildS3SpawnEnv(deps.env, opts);

        let datasetS3Uri = datasetInput;
        if (!datasetInput.startsWith("s3://") && datasetS3Target) {
          const seedExit = await deps.spawnCommand({
            cmd: [nodeAgentBin, "seed-s3", datasetInput, datasetS3Target],
            env: jobEnv,
          });
          if (seedExit !== 0) {
            throw new Error(
              `Dataset S3 upload (${nodeAgentBin} seed-s3) exited with code ${seedExit}`,
            );
          }
          datasetS3Uri = datasetS3Target;
        }

        const jobParams: Record<string, unknown> = {};
        const chunks = asInt(opts.chunks, "chunks");
        if (chunks !== undefined) jobParams.chunks = chunks;
        if (opts["allow-requantize"]) jobParams.allowRequantize = true;
        const epochs = asInt(opts.epochs, "epochs");
        if (epochs !== undefined) jobParams.epochs = epochs;
        const lr = asFloat(opts["learning-rate"], "learning-rate") ?? asFloat(opts.lr, "lr");
        if (lr !== undefined) jobParams.learningRate = lr;

        const createRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/jobs`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({
            ...(asString(opts.id) ? { id: asString(opts.id) } : {}),
            kind,
            ...(baseModelId ? { baseModelId } : {}),
            ...(baseS3Uri ? { baseS3Uri } : {}),
            datasetS3Uri,
            outputS3Uri,
            ...(targetQuant ? { targetQuant } : {}),
            params: jobParams,
          }),
        });
        const createBody = await readJsonSafe(createRes);
        if (!createRes.ok) {
          throw new Error(
            `POST /api/v1/jobs failed (${createRes.status}): ${JSON.stringify(createBody)}`,
          );
        }
        const jobId = String(createBody.id);
        const createdJob = (createBody.job ?? {}) as Record<string, unknown>;
        const resolvedBaseS3Uri = String(createdJob.baseS3Uri ?? baseS3Uri ?? "");

        await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/jobs/${encodeURIComponent(jobId)}`, {
          method: "PATCH",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({ status: "running" }),
        });

        const runSpec: Record<string, unknown> = {
          id: jobId,
          kind,
          baseS3Uri: resolvedBaseS3Uri,
          datasetS3Uri,
          outputS3Uri,
          ...(targetQuant ? { targetQuant } : {}),
          params: jobParams,
          ...(asString(opts["s3-endpoint-url"])
            ? { s3EndpointUrl: asString(opts["s3-endpoint-url"]) }
            : {}),
          ...(asString(opts["s3-region"]) ? { s3Region: asString(opts["s3-region"]) } : {}),
          ...(asString(opts["s3-access-key-id"])
            ? { s3AccessKeyId: asString(opts["s3-access-key-id"]) }
            : {}),
          ...(asString(opts["s3-secret-access-key"])
            ? { s3SecretAccessKey: asString(opts["s3-secret-access-key"]) }
            : {}),
        };

        const runExit = await deps.spawnCommand({
          cmd: [nodeAgentBin, "run-job", JSON.stringify(runSpec)],
          env: jobEnv,
        });
        if (runExit !== 0) {
          await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/jobs/${encodeURIComponent(jobId)}`, {
            method: "PATCH",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${token}`,
            },
            body: JSON.stringify({
              status: "failed",
              errorMessage: `${nodeAgentBin} run-job exited with code ${runExit}`,
            }),
          });
          throw new Error(
            `Adaptation job '${jobId}' failed (${nodeAgentBin} run-job exit ${runExit})`,
          );
        }

        const completeRes = await deps.fetchImpl(
          `${cfg.controlPlaneUrl}/api/v1/jobs/${encodeURIComponent(jobId)}`,
          {
            method: "PATCH",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${token}`,
            },
            body: JSON.stringify({ status: "completed" }),
          },
        );
        const completeBody = await readJsonSafe(completeRes);

        const registerModelId = asString(opts["register-model"]);
        if (registerModelId) {
          const regRes = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/models`, {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${token}`,
            },
            body: JSON.stringify({
              id: registerModelId,
              displayName: asString(opts.name) ?? registerModelId,
              hfRepo: asString(opts["hf-repo"]) ?? `adapted/${registerModelId}`,
              s3Uri: outputS3Uri,
              format: "gguf",
              engine: "llama-server",
              vramRequiredMb: asInt(opts["vram-mb"], "vram-mb") ?? 8192,
              engineConfig: {
                contextLength: asInt(opts["context-length"], "context-length") ?? 32768,
                toolCallGrammar: true,
                cacheReuseTokens: 256,
              },
            }),
          });
          if (!regRes.ok) {
            const regErr = await readJsonSafe(regRes);
            throw new Error(
              `POST /api/v1/models for --register-model '${registerModelId}' failed (${regRes.status}): ${JSON.stringify(regErr)}`,
            );
          }
        }

        if (emitJson) {
          deps.stdout(
            JSON.stringify({
              id: jobId,
              job: completeBody.job ?? createdJob,
              ...(registerModelId ? { registeredModelId: registerModelId } : {}),
            }),
          );
        } else {
          deps.stdout(`Completed adaptation job '${jobId}' (${kind}) -> ${outputS3Uri}`);
        }
        return 0;
      }

      if (action === "gate") {
        const baselinePath = asString(opts.baseline);
        const candidatePath = asString(opts.candidate);
        if (!baselinePath || !candidatePath) {
          throw new Error(
            "Usage: ngpu adapt gate --baseline <scorecard.json> --candidate <scorecard.json> [--job-id <id>] [--max-regression-pct <n>]",
          );
        }
        const maxRegressionPct = asFloat(opts["max-regression-pct"], "max-regression-pct") ?? 0;
        const baselineSc = await loadScorecardFile(baselinePath);
        const candidateSc = await loadScorecardFile(candidatePath);
        const comparison = compareScorecards(baselineSc, candidateSc, {
          maxRegressionPct,
        });

        const jobId = asString(opts["job-id"]) ?? asString(opts.id);
        let updatedJob: unknown = null;
        if (jobId) {
          const token = requireToken(cfg);
          const patchRes = await deps.fetchImpl(
            `${cfg.controlPlaneUrl}/api/v1/jobs/${encodeURIComponent(jobId)}`,
            {
              method: "PATCH",
              headers: {
                "Content-Type": "application/json",
                Authorization: `Bearer ${token}`,
              },
              body: JSON.stringify({
                status: comparison.passed ? "promoted" : "rejected",
                baselineScorePct: comparison.baselinePassRatePct,
                candidateScorePct: comparison.candidatePassRatePct,
              }),
            },
          );
          const patchBody = await readJsonSafe(patchRes);
          if (!patchRes.ok) {
            throw new Error(
              `PATCH /api/v1/jobs/${jobId} failed (${patchRes.status}): ${JSON.stringify(patchBody)}`,
            );
          }
          updatedJob = patchBody.job ?? null;
        }

        if (emitJson) {
          deps.stdout(
            JSON.stringify({
              passed: comparison.passed,
              status: comparison.passed ? "promoted" : "rejected",
              comparison,
              ...(jobId ? { jobId, job: updatedJob } : {}),
            }),
          );
        } else {
          deps.stdout(
            `Promotion gate ${comparison.passed ? "PASSED (promoted)" : "FAILED (rejected)"}: ${comparison.baselinePassRatePct.toFixed(2)}% -> ${comparison.candidatePassRatePct.toFixed(2)}% (delta ${comparison.passRateDeltaPct >= 0 ? "+" : ""}${comparison.passRateDeltaPct.toFixed(2)}%, ttftDelta ${comparison.ttftDeltaMs}ms)`,
          );
        }
        return comparison.passed ? 0 : 1;
      }

      throw new Error(
        `Unknown adapt subcommand '${action}'. Expected 'quantize', 'finetune', 'jobs', or 'gate'.`,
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
        const keys = Array.isArray(body.keys) ? (body.keys as Array<Record<string, unknown>>) : [];
        if (emitJson) {
          deps.stdout(JSON.stringify({ keys }, null, 2));
        } else if (keys.length === 0) {
          deps.stdout("No API keys found.");
        } else {
          for (const k of keys) {
            const status = k.revokedAt || k.enabled === false ? "revoked" : "active";
            const allowed = Array.isArray(k.allowedModels)
              ? (k.allowedModels as string[]).join(",")
              : "*";
            const pinnedProv =
              typeof k.providerId === "string" && k.providerId.length > 0
                ? k.providerId
                : "default";
            deps.stdout(
              `${String(k.id)}\t${String(k.prefix)}...\t${status}\tmodels=${allowed}\tprovider=${pinnedProv}\t${String(k.name)}`,
            );
          }
        }
        return 0;
      }

      if (action === "create") {
        const name = asString(opts.name) ?? "harness-key";
        const allowedModels = splitCsv(opts.models);
        const providerId = asString(opts.provider) ?? asString(opts["provider-id"]);
        const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/keys`, {
          method: "POST",
          headers: {
            "Content-Type": "application/json",
            Authorization: `Bearer ${token}`,
          },
          body: JSON.stringify({
            name,
            ...(allowedModels.length > 0 ? { allowedModels } : {}),
            ...(providerId ? { providerId } : {}),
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
          const pinNote =
            typeof body.providerId === "string" && body.providerId.length > 0
              ? ` [provider=${body.providerId}]`
              : "";
          deps.stdout(`Created API key (${String(body.id)})${pinNote}:\n${String(body.rawKey)}`);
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
      const nodeAgentBin = asString(opts["node-agent-bin"]) ?? defaultNodeAgentBin(deps.env);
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
      const peerAddr = asString(opts["peer-addr"]);
      if (peerAddr) {
        args.push("--peer-addr", peerAddr);
      }
      const rdmaDevice = asString(opts["rdma-device"]);
      if (rdmaDevice) {
        args.push("--rdma-device", rdmaDevice);
      }
      if (opts.once) {
        args.push("--once");
      }

      const joinEnv: Record<string, string | undefined> = {
        ...deps.env,
        ...(asString(opts["cache-dir"]) ? { WORKER_CACHE_DIR: asString(opts["cache-dir"]) } : {}),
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
      const cloudMachines = Array.isArray(body.cloudMachines)
        ? (body.cloudMachines as Array<Record<string, unknown>>)
        : [];
      const failedAttempts = Array.isArray(body.failedAttempts)
        ? (body.failedAttempts as Array<Record<string, unknown>>)
        : [];

      if (emitJson) {
        deps.stdout(
          JSON.stringify({ workers, standbyNodes, cloudMachines, failedAttempts }, null, 2),
        );
      } else {
        deps.stdout(
          `Warm workers: ${workers.length} | Standby nodes: ${standbyNodes.length} | Cloud machines: ${cloudMachines.length}`,
        );
        for (const w of workers) {
          deps.stdout(
            `  [worker]  ${String(w.workerId)} model=${String(w.modelId)} inFlight=${String(w.inFlight)} idleMs=${String(w.idleMs)} url=${String(w.inferenceBaseUrl)}`,
          );
        }
        for (const n of standbyNodes) {
          const peer =
            typeof n.peerAddr === "string" && n.peerAddr.length > 0 ? ` peer=${n.peerAddr}` : "";
          const rdma =
            typeof n.rdmaDevice === "string" && n.rdmaDevice.length > 0
              ? ` rdma=${n.rdmaDevice}`
              : n.rdmaCapable === true
                ? " rdma=capable"
                : " rdma=none";
          const workerTag =
            typeof n.activeWorkerId === "string" && n.activeWorkerId.length > 0
              ? ` worker=${n.activeWorkerId}`
              : "";
          deps.stdout(
            `  [standby] ${String(n.nodeId)} host=${String(n.hostname)} vram=${String(n.vramMb)}MiB busy=${Boolean(n.busy)}${peer}${rdma}${workerTag}`,
          );
        }
        const typeOf = (ordered: Record<string, unknown>) =>
          typeof ordered.instanceType === "string"
            ? ` instanceType=${JSON.stringify(ordered.instanceType)}`
            : "";
        for (const m of cloudMachines) {
          const error =
            typeof m.deletionError === "string" ? ` error=${JSON.stringify(m.deletionError)}` : "";
          // The ID and the error come from the provider
          deps.stdout(
            printable(
              `  [cloud]   ${String(m.providerInstanceId ?? "(no ID yet)")} provider=${String(m.providerId)}${typeOf(m)} state=${String(m.state)} model=${String(m.modelId)} worker=${String(m.workerId)}${error}`,
            ),
          );
        }
        for (const a of failedAttempts) {
          // The reason can be the provider's own words, or those of an engine on a node
          deps.stdout(
            printable(
              `  [failed]  model=${String(a.modelId)} provider=${String(a.providerId)}${typeOf(a)} ${roughly(Number(a.agoMs))} ago: ${String(a.reason)}`,
            ),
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
      const providerFilter = asString(opts.provider) ?? asString(opts["provider-id"]);
      const engineFilter = asString(opts.engine);
      const keyFilter = asString(opts["key-id"]);
      const limit = asInt(opts.limit, "limit");
      if (modelFilter) params.set("modelId", modelFilter);
      if (providerFilter) params.set("providerId", providerFilter);
      if (engineFilter) params.set("engine", engineFilter);
      if (keyFilter) params.set("apiKeyId", keyFilter);
      if (limit !== undefined) params.set("limit", String(limit));

      const qs = params.toString();
      const res = await deps.fetchImpl(`${cfg.controlPlaneUrl}/api/v1/usage${qs ? `?${qs}` : ""}`);
      const body = await readJsonSafe(res);
      if (!res.ok) {
        throw new Error(`GET /api/v1/usage failed (${res.status}): ${JSON.stringify(body)}`);
      }
      const usage = Array.isArray(body.usage) ? (body.usage as Array<Record<string, unknown>>) : [];

      let promptTokens = 0;
      let completionTokens = 0;
      let cachedTokens = 0;
      let ttftSum = 0;
      let warmTtftSum = 0;
      let ttftCount = 0;
      let promptTpsSum = 0;
      let promptTpsCount = 0;
      let genTpsSum = 0;
      let genTpsCount = 0;
      const enginesSet = new Set<string>();

      for (const row of usage) {
        promptTokens += Number(row.promptTokens ?? 0);
        completionTokens += Number(row.completionTokens ?? 0);
        cachedTokens += Number(row.cachedTokens ?? 0);
        if (typeof row.engine === "string" && row.engine.length > 0) {
          enginesSet.add(row.engine);
        }
        if (typeof row.ttftMs === "number" && row.ttftMs > 0) {
          ttftSum += row.ttftMs;
          const cold =
            typeof row.coldStartMs === "number" && row.coldStartMs > 0 ? row.coldStartMs : 0;
          warmTtftSum += Math.max(1, row.ttftMs - cold);
          ttftCount += 1;
        }
        if (typeof row.promptTokPerSec === "number" && row.promptTokPerSec > 0) {
          promptTpsSum += row.promptTokPerSec;
          promptTpsCount += 1;
        }
        if (typeof row.generationTokPerSec === "number" && row.generationTokPerSec > 0) {
          genTpsSum += row.generationTokPerSec;
          genTpsCount += 1;
        }
      }
      const cacheHitPct =
        promptTokens > 0 ? Number(((cachedTokens / promptTokens) * 100).toFixed(1)) : 0;
      const avgTtftMs = ttftCount > 0 ? Math.round(ttftSum / ttftCount) : null;
      const avgWarmTtftMs = ttftCount > 0 ? Math.round(warmTtftSum / ttftCount) : null;
      const avgPromptTokPerSec =
        promptTpsCount > 0 ? Number((promptTpsSum / promptTpsCount).toFixed(1)) : null;
      const avgGenerationTokPerSec =
        genTpsCount > 0 ? Number((genTpsSum / genTpsCount).toFixed(1)) : null;
      const engines = Array.from(enginesSet);

      if (emitJson) {
        deps.stdout(
          JSON.stringify(
            {
              events: usage.length,
              promptTokens,
              completionTokens,
              cachedTokens,
              cacheHitPct,
              avgTtftMs,
              avgWarmTtftMs,
              avgPromptTokPerSec,
              avgGenerationTokPerSec,
              engines,
              usage,
            },
            null,
            2,
          ),
        );
      } else {
        const parts = [
          `Events: ${usage.length}`,
          `Prompt tokens: ${promptTokens} (cached: ${cachedTokens}, ${cacheHitPct}%)`,
          `Completion tokens: ${completionTokens}`,
          `Avg TTFT: ${avgTtftMs !== null ? `${avgTtftMs}ms` : "n/a"}`,
          `Prompt: ${avgPromptTokPerSec !== null ? `${avgPromptTokPerSec} tok/s` : "n/a"}`,
          `Gen: ${avgGenerationTokPerSec !== null ? `${avgGenerationTokPerSec} tok/s` : "n/a"}`,
        ];
        if (engines.length > 0) {
          parts.push(`Engines: ${engines.join(",")}`);
        }
        deps.stdout(parts.join(" | "));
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
