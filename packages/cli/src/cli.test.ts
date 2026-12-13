import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createControlPlaneApp } from "../../../apps/control-plane/src/app.ts";
import { createAuth } from "../../../apps/control-plane/src/auth.ts";
import { bootstrapSchema, createDatabase } from "../../db/src/index.ts";
import { type SpawnCommandRequest, loadConfig, runNgpuCli } from "./index.ts";

describe("@neargpu/cli (`ngpu`)", () => {
  test("authenticates via email & Better Auth deviceAuthorization flow and saves 0600 config", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-auth-"));
    const configPath = join(tmp, "sub", "config.json");
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });

    try {
      await bootstrapSchema(db, pglite);
      const auth = createAuth(db, {
        baseURL: "http://cp.local",
        secret: "test-secret-with-at-least-32-characters-long!!",
      });
      const app = createControlPlaneApp({
        db,
        auth,
        internalSharedSecret: "internal-test-secret",
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
      });

      const fetchImpl: typeof fetch = (async (input, init) => {
        if (input instanceof Request) {
          return await app.fetch(input);
        }
        return await app.request(String(input), init);
      }) as typeof fetch;

      const out: string[] = [];
      const err: string[] = [];

      // 1. Email sign-up login
      const signUpExit = await runNgpuCli(
        [
          "login",
          "--control-plane-url",
          "http://cp.local",
          "--gateway-url",
          "http://gw.local",
          "--cluster-token",
          "cluster-tok-1",
          "--email",
          "operator@local.inference",
          "--password",
          "StrongOperatorPassword123!",
          "--name",
          "Operator One",
          "--sign-up",
          "--json",
        ],
        {
          fetchImpl,
          configPath,
          stdout: (l) => out.push(l),
          stderr: (l) => err.push(l),
          env: {},
        },
      );
      expect(signUpExit).toBe(0);
      expect(err).toEqual([]);

      const fileStat = await stat(configPath);
      expect(fileStat.mode & 0o777).toBe(0o600);

      const savedAfterEmail = await loadConfig(configPath, {});
      expect(savedAfterEmail.controlPlaneUrl).toBe("http://cp.local");
      expect(savedAfterEmail.gatewayUrl).toBe("http://gw.local");
      expect(savedAfterEmail.clusterToken).toBe("cluster-tok-1");
      expect(typeof savedAfterEmail.token).toBe("string");
      expect((savedAfterEmail.token ?? "").length).toBeGreaterThan(10);

      const operatorBearer = savedAfterEmail.token!;

      // 2. OAuth 2.0 Device Authorization flow (`ngpu login --device`):
      //    Exercises `authorization_pending` -> `slow_down` (+1000ms backoff) -> real Better Auth `/api/auth/device/approve` & `/api/auth/device/token` redemption!
      const deviceConfigPath = join(tmp, "device-config.json");
      const deviceErr: string[] = [];
      const sleepCalls: number[] = [];
      let tokenAttempt = 0;
      let capturedUserCode = "";

      const deviceFetchImpl: typeof fetch = (async (input, init) => {
        const req =
          input instanceof Request ? input : new Request(String(input), init);
        const url = new URL(req.url);
        if (url.pathname === "/api/auth/device/token") {
          tokenAttempt += 1;
          if (tokenAttempt === 1) {
            return Response.json(
              {
                error: "authorization_pending",
                error_description: "User has not approved the code yet",
              },
              { status: 400 },
            );
          }
          if (tokenAttempt === 2) {
            return Response.json(
              {
                error: "slow_down",
                error_description: "Polling too frequently",
              },
              { status: 400 },
            );
          }
          // Before forwarding attempt #3 to real Better Auth `/api/auth/device/token`,
          // simulate the browser claiming (`GET /api/auth/device?user_code=...`) and approving (`POST /api/auth/device/approve`)!
          const claimRes = await fetchImpl(
            `http://cp.local/api/auth/device?user_code=${encodeURIComponent(capturedUserCode)}`,
            {
              headers: {
                Authorization: `Bearer ${operatorBearer}`,
              },
            },
          );
          expect(claimRes.status).toBe(200);

          const approveRes = await fetchImpl(
            "http://cp.local/api/auth/device/approve",
            {
              method: "POST",
              headers: {
                "Content-Type": "application/json",
                Authorization: `Bearer ${operatorBearer}`,
              },
              body: JSON.stringify({ userCode: capturedUserCode }),
            },
          );
          expect(approveRes.status).toBe(200);
        }
        return await fetchImpl(req);
      }) as typeof fetch;

      const deviceExit = await runNgpuCli(
        [
          "login",
          "--control-plane-url",
          "http://cp.local",
          "--device",
          "--poll-interval-ms",
          "50",
          "--timeout-sec",
          "30",
          "--json",
        ],
        {
          fetchImpl: deviceFetchImpl,
          configPath: deviceConfigPath,
          stdout: (l) => out.push(l),
          stderr: (l) => deviceErr.push(l),
          env: {},
          onDeviceCode: async (prompt) => {
            capturedUserCode = prompt.userCode;
          },
          sleepMs: async (ms) => {
            sleepCalls.push(ms);
          },
        },
      );

      expect(deviceExit).toBe(0);
      expect(tokenAttempt).toBe(3);
      expect(sleepCalls).toEqual([50, 50, 1050]);
      expect(deviceErr.some((m) => m.includes(capturedUserCode))).toBe(true);
      const deviceStat = await stat(deviceConfigPath);
      expect(deviceStat.mode & 0o777).toBe(0o600);

      const deviceCfg = await loadConfig(deviceConfigPath, {});
      expect(typeof deviceCfg.token).toBe("string");
      expect((deviceCfg.token ?? "").length).toBeGreaterThan(10);

      // Confirm device-issued session token authorizes protected /api/v1/keys
      const keysOut: string[] = [];
      const keysExit = await runNgpuCli(["keys", "list", "--json"], {
        fetchImpl,
        configPath: deviceConfigPath,
        stdout: (l) => keysOut.push(l),
        stderr: (l) => err.push(l),
        env: {},
      });
      expect(keysExit).toBe(0);
      expect(JSON.parse(keysOut[0]!).keys).toEqual([]);
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("manages providers, models push (seed-s3), fallback deployments, keys, node join, fleet, and usage", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-ops-"));
    const configPath = join(tmp, "config.json");
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });

    try {
      await bootstrapSchema(db, pglite);
      const internalSecret = "internal-usage-sec";
      const auth = createAuth(db, {
        baseURL: "http://cp.local",
        secret: "test-secret-with-at-least-32-characters-long!!",
      });
      const app = createControlPlaneApp({
        db,
        auth,
        internalSharedSecret: internalSecret,
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
      });

      const fleetHeadersSeen: Array<string | null> = [];
      const fetchImpl: typeof fetch = (async (input, init) => {
        const req =
          input instanceof Request ? input : new Request(String(input), init);
        const url = new URL(req.url);
        if (url.host === "gw.local" && url.pathname === "/internal/fleet") {
          fleetHeadersSeen.push(req.headers.get("x-cluster-token"));
          return Response.json({
            workers: [
              {
                workerId: "wrk-standby-1",
                modelId: "qwen-cli",
                inFlight: 1,
                idleMs: 0,
                inferenceBaseUrl: "tunnel://wrk-standby-1",
              },
            ],
            standbyNodes: [
              {
                nodeId: "mac-studio-2",
                hostname: "mac-studio.local",
                vramMb: 65536,
                busy: true,
              },
            ],
          });
        }
        return await app.fetch(req);
      }) as typeof fetch;

      const spawned: SpawnCommandRequest[] = [];
      const run = async (args: string[]) => {
        const out: string[] = [];
        const err: string[] = [];
        const code = await runNgpuCli(args, {
          fetchImpl,
          configPath,
          env: {},
          stdout: (l) => out.push(l),
          stderr: (l) => err.push(l),
          spawnCommand: async (req) => {
            spawned.push(req);
            return 0;
          },
        });
        return { code, out, err };
      };

      // Login first
      const loginRes = await run([
        "login",
        "--control-plane-url",
        "http://cp.local",
        "--gateway-url",
        "http://gw.local",
        "--cluster-token",
        "cluster-secret-xyz",
        "--email",
        "ops@local.inference",
        "--password",
        "OpsSecurePassword123!",
        "--sign-up",
      ]);
      expect(loginRes.code).toBe(0);

      // Register primary standby `remote-node` and cloud fallback `aws-ec2`
      expect(
        (
          await run([
            "providers",
            "add",
            "--id",
            "mac-standby",
            "--name",
            "Secondary Mac Standby Pool",
            "--kind",
            "remote-node",
          ])
        ).code,
      ).toBe(0);

      expect(
        (
          await run([
            "providers",
            "add",
            "--id",
            "aws-burst",
            "--name",
            "AWS Burst Pool",
            "--kind",
            "aws-ec2",
            "--endpoint-url",
            "http://127.0.0.1:9297",
            "--region",
            "us-east-1",
            "--s3-endpoint-url",
            "http://127.0.0.1:9297",
            "--s3-access-key-id",
            "test",
            "--s3-secret-access-key",
            "test",
          ])
        ).code,
      ).toBe(0);

      const provList = await run(["providers", "list", "--json"]);
      expect(provList.code).toBe(0);
      const providers = JSON.parse(provList.out[0]!).providers as Array<{
        id: string;
        kind: string;
        hasCredentials: boolean;
      }>;
      expect(providers.map((p) => p.id)).toEqual(["mac-standby", "aws-burst"]);
      expect(providers[1]!.hasCredentials).toBe(true);

      // Push GGUF weights via `neargpu-node-agent seed-s3` and register model
      const pushRes = await run([
        "models",
        "push",
        "--id",
        "qwen-cli",
        "--name",
        "Qwen CLI Coder",
        "--file",
        "/models/qwen-coder.gguf",
        "--s3-uri",
        "s3://inference-weights/qwen-coder.gguf",
        "--s3-endpoint-url",
        "http://127.0.0.1:9297",
        "--s3-region",
        "us-east-1",
        "--vram-mb",
        "12288",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(pushRes.code).toBe(0);
      expect(spawned.length).toBe(1);
      expect(spawned[0]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "seed-s3",
        "/models/qwen-coder.gguf",
        "s3://inference-weights/qwen-coder.gguf",
      ]);
      expect(spawned[0]!.env.AWS_ENDPOINT_URL).toBe("http://127.0.0.1:9297");

      // Create deployment with fallback providers and concurrency scale-out threshold
      const depCreate = await run([
        "deployments",
        "create",
        "--id",
        "dep-qwen-cli",
        "--model",
        "qwen-cli",
        "--provider",
        "mac-standby",
        "--fallback-providers",
        "aws-burst",
        "--max-replicas",
        "3",
        "--max-concurrent",
        "2",
        "--idle-timeout",
        "120",
        "--json",
      ]);
      expect(depCreate.code).toBe(0);

      const depList = await run(["deployments", "list", "--json"]);
      expect(depList.code).toBe(0);
      const deployments = JSON.parse(depList.out[0]!).deployments as Array<
        Record<string, unknown>
      >;
      expect(deployments.length).toBe(1);
      expect(deployments[0]!.fallbackProviderIds).toEqual(["aws-burst"]);
      expect(deployments[0]!.maxConcurrentPerWorker).toBe(2);
      expect(deployments[0]!.maxReplicas).toBe(3);

      // Issue, list, and revoke scoped harness API key
      const keyCreate = await run([
        "keys",
        "create",
        "--name",
        "opencode-macbook",
        "--models",
        "qwen-cli",
        "--json",
      ]);
      expect(keyCreate.code).toBe(0);
      const createdKey = JSON.parse(keyCreate.out[0]!) as {
        id: string;
        rawKey: string;
      };
      expect(createdKey.rawKey.startsWith("ngpu_sk_")).toBe(true);

      const keyRevoke = await run([
        "keys",
        "revoke",
        createdKey.id,
        "--json",
      ]);
      expect(keyRevoke.code).toBe(0);
      expect(JSON.parse(keyRevoke.out[0]!).revoked).toBe(true);

      const keyList = await run(["keys", "list", "--json"]);
      const listedKeys = JSON.parse(keyList.out[0]!).keys as Array<{
        id: string;
        revokedAt: string | null;
      }>;
      expect(listedKeys[0]!.id).toBe(createdKey.id);
      expect(listedKeys[0]!.revokedAt).not.toBeNull();

      // Join standby Mac node via `ngpu node join`
      const joinRes = await run([
        "node",
        "join",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--node-id",
        "mac-studio-2",
        "--vram-mb",
        "65536",
        "--cache-dir",
        "/tmp/ngpu-cache",
        "--once",
      ]);
      expect(joinRes.code).toBe(0);
      expect(spawned[1]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "standby",
        "--gateway-url",
        "http://gw.local",
        "--cluster-token",
        "cluster-secret-xyz",
        "--node-id",
        "mac-studio-2",
        "--vram-mb",
        "65536",
        "--once",
      ]);
      expect(spawned[1]!.env.WORKER_CACHE_DIR).toBe("/tmp/ngpu-cache");

      // Fleet inspection
      const fleetRes = await run(["fleet", "--json"]);
      expect(fleetRes.code).toBe(0);
      expect(fleetHeadersSeen).toEqual(["cluster-secret-xyz"]);
      const fleetJson = JSON.parse(fleetRes.out[0]!) as {
        workers: unknown[];
        standbyNodes: unknown[];
      };
      expect(fleetJson.workers.length).toBe(1);
      expect(fleetJson.standbyNodes.length).toBe(1);

      // Seed usage event & inspect via `ngpu usage`
      await fetchImpl("http://cp.local/internal/usage", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": internalSecret,
        },
        body: JSON.stringify({
          modelId: "qwen-cli",
          promptTokens: 420,
          completionTokens: 85,
          ttftMs: 140,
          totalLatencyMs: 650,
          coldStartMs: 0,
        }),
      });

      const usageRes = await run([
        "usage",
        "--model",
        "qwen-cli",
        "--json",
      ]);
      expect(usageRes.code).toBe(0);
      const usageJson = JSON.parse(usageRes.out[0]!) as {
        events: number;
        promptTokens: number;
        completionTokens: number;
        avgTtftMs: number;
      };
      expect(usageJson.events).toBe(1);
      expect(usageJson.promptTokens).toBe(420);
      expect(usageJson.completionTokens).toBe(85);
      expect(usageJson.avgTtftMs).toBe(140);
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });
});
