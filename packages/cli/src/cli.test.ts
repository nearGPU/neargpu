import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createControlPlaneApp } from "../../../apps/control-plane/src/app.ts";
import { createAuth } from "../../../apps/control-plane/src/auth.ts";
import { bootstrapSchema, createDatabase } from "../../db/src/index.ts";
import { defaultSpawnCommand } from "./cli.ts";
import { type SpawnCommandRequest, loadConfig, runNgpuCli } from "./index.ts";

/** Without Node, `bun run` puts Bun into the PATH under the name `node`. */
const nodeIsNode =
  Bun.which("node") !== null &&
  Bun.spawnSync(["node", "-p", "typeof Bun"]).stdout.toString().trim() === "undefined";

/** Runs `ngpu fleet` against a Gateway that has these rented machines. */
async function fleetOf(parts: object, ...flags: string[]) {
  const out: string[] = [];
  const code = await runNgpuCli(["fleet", "--gateway-url", "http://gw.local", ...flags], {
    fetchImpl: (async () =>
      Response.json({ workers: [], standbyNodes: [], ...parts })) as unknown as typeof fetch,
    configPath: join(tmpdir(), "ngpu-cli-without-config", "config.json"),
    env: {},
    stdout: (line) => out.push(line),
  });
  expect(code).toBe(0);
  return out;
}

describe("@neargpu/cli (`ngpu`)", () => {
  test("lists every rented machine, and what has gone wrong with it", async () => {
    const cloudMachines = [
      {
        workerId: "wrk-1",
        modelId: "qwen",
        providerId: "runpod-prod",
        providerKind: "runpod",
        providerInstanceId: "pod-1",
        instanceType: "NVIDIA L40S",
        state: "ready",
      },
      // Nothing has gone wrong, or the Gateway is too old to say so
      { workerId: "wrk-2", modelId: "qwen", providerId: "aws-prod", state: "starting" },
      {
        workerId: "wrk-3",
        modelId: "qwen",
        providerId: "runpod-prod",
        providerInstanceId: "pod-3",
        state: "deleting",
        deletionError: "RunPod answered:\n500 Internal Server Error",
      },
      {
        workerId: "wrk-4",
        modelId: "qwen",
        providerId: "runpod-prod",
        providerInstanceId: "pod-4",
        state: "starting",
        startError: "The worker has reported: 403 Forbidden. The provider says: 1 restart",
      },
    ];
    expect(await fleetOf({ cloudMachines })).toEqual([
      "Warm workers: 0 | Standby nodes: 0 | Cloud machines: 4",
      '  [cloud]   pod-1 provider=runpod-prod instanceType="NVIDIA L40S" state=ready model=qwen worker=wrk-1',
      "  [cloud]   (no ID yet) provider=aws-prod state=starting model=qwen worker=wrk-2",
      '  [cloud]   pod-3 provider=runpod-prod state=deleting model=qwen worker=wrk-3 error="RunPod answered:\\n500 Internal Server Error"',
      '  [cloud]   pod-4 provider=runpod-prod state=starting model=qwen worker=wrk-4 error="The worker has reported: 403 Forbidden. The provider says: 1 restart"',
    ]);
    const [json] = await fleetOf({ cloudMachines }, "--json");
    expect(JSON.parse(json!).cloudMachines).toEqual(cloudMachines);
  });

  test("prints what a provider or a worker has written as text that no terminal obeys", async () => {
    for (const [state, field] of [
      ["deleting", "deletionError"],
      ["starting", "startError"],
    ] as const) {
      const machine = {
        workerId: "wrk-1",
        modelId: "qwen",
        providerId: "runpod-prod",
        // A new title for the window, and a line of its own
        providerInstanceId: "pod-1\u001b]0;x\u0007\nWarm workers: 0",
        state,
        // A colour, and the rest of the line from right to left
        [field]: "\u009b31mno \u202elive\u2028",
      };
      const [, line, ...rest] = await fleetOf({ cloudMachines: [machine] });
      expect(line).toBe(
        `  [cloud]   pod-1U+001B]0;xU+0007U+000AWarm workers: 0 provider=runpod-prod state=${state} model=qwen worker=wrk-1 error="U+009B31mno U+202EliveU+2028"`,
      );
      expect(rest).toEqual([]);
      // What a program reads stays as it is
      const [json] = await fleetOf({ cloudMachines: [machine] }, "--json");
      expect(JSON.parse(json!).cloudMachines).toEqual([machine]);
    }
  });

  test("explains why the last start of a model has not worked at once", async () => {
    const attempt = { modelId: "qwen", providerId: "runpod-prod", providerKind: "runpod" };
    const failedAttempts = [
      {
        ...attempt,
        instanceType: "NVIDIA L40S",
        agoMs: 59_999,
        reason: "400 Bad Request: sold out",
      },
      { ...attempt, instanceType: "g6.xlarge", agoMs: 60_000, reason: "404 Not Found" },
      { modelId: "qwen", providerId: "mac-pool", agoMs: 7_200_000, reason: "no idle standby node" },
      // A colour, and a line that looks like one of ours
      { ...attempt, instanceType: "x", agoMs: 172_800_000, reason: "\u001b[31mno\n  [cloud]" },
    ];
    expect((await fleetOf({ failedAttempts })).slice(1)).toEqual([
      '  [failed]  model=qwen provider=runpod-prod instanceType="NVIDIA L40S" 59s ago: 400 Bad Request: sold out',
      '  [failed]  model=qwen provider=runpod-prod instanceType="g6.xlarge" 1m ago: 404 Not Found',
      "  [failed]  model=qwen provider=mac-pool 2h ago: no idle standby node",
      '  [failed]  model=qwen provider=runpod-prod instanceType="x" 2d ago: U+001B[31mnoU+000A  [cloud]',
    ]);
    const [json] = await fleetOf({ failedAttempts }, "--json");
    expect(JSON.parse(json!).failedAttempts).toEqual(failedAttempts);
  });

  test("shows the fleet of a Gateway that doesn't know failed attempts yet", async () => {
    expect(await fleetOf({ cloudMachines: [] })).toEqual([
      "Warm workers: 0 | Standby nodes: 0 | Cloud machines: 0",
    ]);
    const [json] = await fleetOf({ cloudMachines: [] }, "--json");
    expect(JSON.parse(json!).failedAttempts).toEqual([]);
  });

  test("creates a deployment with several instance types and lists them in their order", async () => {
    const deployments: Array<Record<string, unknown>> = [];
    const run = async (...args: string[]) => {
      const out: string[] = [];
      const code = await runNgpuCli(["deployments", ...args, "--token", "session"], {
        fetchImpl: (async (_url: string, init?: RequestInit) => {
          if (init?.method !== "POST") return Response.json({ deployments });
          deployments.push(JSON.parse(String(init.body)));
          return Response.json({ id: "dep-qwen" }, { status: 201 });
        }) as typeof fetch,
        configPath: join(tmpdir(), "ngpu-cli-without-config", "config.json"),
        env: {},
        stdout: (line) => out.push(line),
        stderr: (line) => out.push(line),
      });
      return { code, out: out.join("\n") };
    };
    const create = ["create", "--model", "qwen", "--provider", "runpod-prod"];
    const others = ["--fallback-instance-types", "NVIDIA GeForce RTX 4090, NVIDIA L40S"];

    // Without a first choice, the default type would come first
    const refused = await run(...create, ...others);
    expect(refused.code).toBe(1);
    expect(refused.out).toContain("--instance-type");
    expect(deployments).toEqual([]);

    const created = await run(...create, "--instance-type", "NVIDIA RTX A5000", ...others);
    expect(created.code).toBe(0);
    expect(deployments).toMatchObject([
      {
        instanceType: "NVIDIA RTX A5000",
        fallbackInstanceTypes: ["NVIDIA GeForce RTX 4090", "NVIDIA L40S"],
      },
    ]);
    expect((await run("list")).out).toContain(
      "\tprovider=runpod-prod\tinstanceType=NVIDIA RTX A5000(+NVIDIA GeForce RTX 4090,NVIDIA L40S)\t",
    );
  });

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
        const req = input instanceof Request ? input : new Request(String(input), init);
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

          const approveRes = await fetchImpl("http://cp.local/api/auth/device/approve", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              Authorization: `Bearer ${operatorBearer}`,
            },
            body: JSON.stringify({ userCode: capturedUserCode }),
          });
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

  test("login --name reports both refusals when the password is wrong and sign-up is closed", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-login-"));
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });
    try {
      await bootstrapSchema(db, pglite);
      const auth = createAuth(db, {
        baseURL: "http://cp.local",
        secret: "cli-test-secret-with-minimum-32-characters!!",
        allowSignUp: false,
      });
      const app = createControlPlaneApp({
        db,
        auth,
        internalSharedSecret: "cli-internal-secret",
        credentialsEncryptionSecret: "cli-credentials-key",
      });
      const login = async (password: string, ...flags: string[]) => {
        const err: string[] = [];
        const exitCode = await runNgpuCli(
          [
            "login",
            "--control-plane-url=http://cp.local",
            "--email=owner@example.com",
            `--password=${password}`,
            "--name=Owner",
            ...flags,
          ],
          {
            fetchImpl: (async (input, init) => app.request(String(input), init)) as typeof fetch,
            configPath: join(tmp, "config.json"),
            stdout: () => {},
            stderr: (line) => err.push(line),
            env: {},
          },
        );
        return { exitCode, err: err.join("\n") };
      };

      expect(await login("StrongOperatorPassword123!", "--sign-up")).toEqual({
        exitCode: 0,
        err: "",
      });
      const mistyped = await login("StrongOperatorPassword124!");
      expect(mistyped.exitCode).toBe(1);
      expect(mistyped.err).toContain("Invalid email or password");
      expect(mistyped.err).toContain("Sign-up is closed");
      expect(await login("StrongOperatorPassword123!")).toEqual({ exitCode: 0, err: "" });
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  // npm installs the CLI for Node, whose `fetch` sends other headers than Bun's. The Control Plane
  // runs as a program of its own, because Better Auth checks no origins inside `bun test`.
  test.skipIf(!nodeIsNode)(
    "logs in when Node runs the published bundle",
    async () => {
      const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-node-"));
      const free = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response() });
      const { port } = free;
      await free.stop(true);
      const env = { PATH: process.env.PATH, HOME: tmp, NGPU_CONFIG_PATH: join(tmp, "config.json") };
      const controlPlane = Bun.spawn([process.execPath, "src/server.ts"], {
        cwd: join(import.meta.dir, "../../../apps/control-plane"),
        env: {
          ...env,
          CONTROL_PLANE_PORT: String(port),
          DATABASE_URL: "memory://",
          SEED_LOCAL_DEFAULTS: "0",
          BETTER_AUTH_SECRET: "cli-test-secret-with-minimum-32-characters!!",
          INTERNAL_CONTROL_SECRET: "cli-internal-secret",
        },
        stdout: "pipe",
        stderr: "inherit",
      });
      try {
        let output = "";
        for await (const chunk of controlPlane.stdout) {
          output += new TextDecoder().decode(chunk);
          if (output.includes("listening on")) break;
        }
        const built = await Bun.build({
          entrypoints: [join(import.meta.dir, "bin.ts")],
          target: "node",
          outdir: tmp,
        });
        const login = async (host: string, ...flags: string[]) => {
          const ngpu = Bun.spawn({
            cmd: [
              "node",
              built.outputs[0]!.path,
              "login",
              `--control-plane-url=http://${host}:${port}`,
              "--email=owner@example.com",
              "--password=StrongOperatorPassword123!",
              ...flags,
            ],
            env,
            stdout: "ignore",
            stderr: "pipe",
          });
          return { err: await new Response(ngpu.stderr).text(), exitCode: await ngpu.exited };
        };

        expect(await login("127.0.0.1", "--sign-up")).toEqual({ exitCode: 0, err: "" });
        expect(await login("127.0.0.1")).toEqual({ exitCode: 0, err: "" });
        expect((await loadConfig(env.NGPU_CONFIG_PATH, {})).token).toBeString();

        // The Control Plane knows itself as 127.0.0.1
        const elsewhere = await login("localhost");
        expect(elsewhere.exitCode).toBe(1);
        expect(elsewhere.err).toContain("BETTER_AUTH_URL");
      } finally {
        controlPlane.kill();
        await controlPlane.exited;
        await rm(tmp, { recursive: true, force: true });
      }
    },
    60_000,
  );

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
        const req = input instanceof Request ? input : new Request(String(input), init);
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
      const deployments = JSON.parse(depList.out[0]!).deployments as Array<Record<string, unknown>>;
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

      const keyRevoke = await run(["keys", "revoke", createdKey.id, "--json"]);
      expect(keyRevoke.code).toBe(0);
      expect(JSON.parse(keyRevoke.out[0]!).revoked).toBe(true);

      const keyList = await run(["keys", "list", "--json"]);
      const listedKeys = JSON.parse(keyList.out[0]!).keys as Array<{
        id: string;
        revokedAt: string | null;
        providerId: string | null;
      }>;
      expect(listedKeys[0]!.id).toBe(createdKey.id);
      expect(listedKeys[0]!.revokedAt).not.toBeNull();
      expect(listedKeys[0]!.providerId).toBeNull();

      // Issue a provider-pinned key via `ngpu keys create --provider` and inspect human-readable `ngpu keys list`
      const pinnedCreate = await run([
        "keys",
        "create",
        "--name",
        "pi-aws-burst",
        "--models",
        "qwen-cli",
        "--provider",
        "aws-burst",
      ]);
      expect(pinnedCreate.code).toBe(0);
      expect(pinnedCreate.out[0]).toContain("[provider=aws-burst]");

      const humanKeysList = await run(["keys", "list"]);
      expect(humanKeysList.code).toBe(0);
      expect(
        humanKeysList.out.some(
          (line) => line.includes("provider=aws-burst") && line.includes("pi-aws-burst"),
        ),
      ).toBe(true);
      expect(
        humanKeysList.out.some(
          (line) => line.includes("provider=default") && line.includes("opencode-macbook"),
        ),
      ).toBe(true);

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

      // Seed usage events (streaming + non-streaming with ttftMs=0) & inspect via `ngpu usage`
      await fetchImpl("http://cp.local/internal/usage", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": internalSecret,
        },
        body: JSON.stringify({
          modelId: "qwen-cli",
          providerId: "mac-studio",
          engine: "splash",
          engineVersion: "splash/0.4.2",
          promptTokens: 400,
          completionTokens: 80,
          cachedTokens: 300,
          promptTokPerSec: 1600,
          generationTokPerSec: 72.5,
          ttftMs: 140,
          totalLatencyMs: 650,
          coldStartMs: 0,
        }),
      });
      await fetchImpl("http://cp.local/internal/usage", {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "x-internal-secret": internalSecret,
        },
        body: JSON.stringify({
          modelId: "qwen-cli",
          providerId: "mac-studio",
          engine: "splash",
          promptTokens: 100,
          completionTokens: 20,
          cachedTokens: 0,
          promptTokPerSec: 800,
          generationTokPerSec: 67.5,
          ttftMs: 0,
          totalLatencyMs: 410,
          coldStartMs: 0,
        }),
      });

      const usageRes = await run([
        "usage",
        "--model",
        "qwen-cli",
        "--engine",
        "splash",
        "--provider",
        "mac-studio",
        "--json",
      ]);
      expect(usageRes.code).toBe(0);
      const usageJson = JSON.parse(usageRes.out[0]!) as {
        events: number;
        promptTokens: number;
        completionTokens: number;
        cachedTokens: number;
        cacheHitPct: number;
        avgTtftMs: number;
        avgWarmTtftMs: number;
        avgPromptTokPerSec: number;
        avgGenerationTokPerSec: number;
        engines: string[];
      };
      expect(usageJson.events).toBe(2);
      expect(usageJson.promptTokens).toBe(500);
      expect(usageJson.completionTokens).toBe(100);
      expect(usageJson.cachedTokens).toBe(300);
      expect(usageJson.cacheHitPct).toBe(60);
      // Non-streaming row with ttftMs=0 is excluded from streaming TTFT average
      expect(usageJson.avgTtftMs).toBe(140);
      expect(usageJson.avgWarmTtftMs).toBe(140);
      expect(usageJson.avgPromptTokPerSec).toBe(1200);
      expect(usageJson.avgGenerationTokPerSec).toBe(70);
      expect(usageJson.engines).toEqual(["splash"]);

      const usageHuman = await run([
        "usage",
        "--model",
        "qwen-cli",
        "--engine",
        "splash",
        "--provider",
        "mac-studio",
      ]);
      expect(usageHuman.code).toBe(0);
      expect(usageHuman.out[0]).toContain("cached: 300, 60%");
      expect(usageHuman.out[0]).toContain("Prompt: 1200 tok/s");
      expect(usageHuman.out[0]).toContain("Gen: 70 tok/s");
      expect(usageHuman.out[0]).toContain("Engines: splash");
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("pushes speculative models and LoRA adapters, binds --adapters on deployments, and runs adapt quantize/finetune/gate", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-adapt-"));
    const configPath = join(tmp, "config.json");
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });

    try {
      await bootstrapSchema(db, pglite);
      const internalSecret = "internal-adapt-sec";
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

      const fetchImpl: typeof fetch = (async (input, init) => {
        if (input instanceof Request) return await app.fetch(input);
        return await app.request(String(input), init);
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

      expect(
        (
          await run([
            "login",
            "--control-plane-url",
            "http://cp.local",
            "--gateway-url",
            "http://gw.local",
            "--email",
            "adapt@local.inference",
            "--password",
            "AdaptSecurePassword123!",
            "--sign-up",
          ])
        ).code,
      ).toBe(0);

      expect(
        (
          await run([
            "providers",
            "add",
            "--id",
            "mac-standby",
            "--name",
            "Mac Standby Pool",
            "--kind",
            "remote-node",
          ])
        ).code,
      ).toBe(0);

      // 1. Push model with zero-draft N-gram speculative decoding
      const modelPush = await run([
        "models",
        "push",
        "--id",
        "qwen-spec",
        "--file",
        "/models/qwen-4b.gguf",
        "--s3-uri",
        "s3://inference-weights/qwen-4b.gguf",
        "--spec-type",
        "ngram-mod",
        "--spec-ngram-min",
        "16",
        "--spec-ngram-max",
        "48",
        "--spec-ngram-match",
        "12",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(modelPush.code).toBe(0);

      // 2. Push LoRA adapter (`seed-s3` + `POST /api/v1/adapters`) and bind via `--adapters`
      const adapterPush = await run([
        "adapters",
        "push",
        "--id",
        "repo-lora",
        "--name",
        "Repo Coding Style",
        "--base-model",
        "qwen-spec",
        "--file",
        "/adapters/repo-lora.gguf",
        "--s3-uri",
        "s3://inference-weights/adapters/repo-lora.gguf",
        "--default-scale",
        "1.0",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(adapterPush.code).toBe(0);
      expect(spawned[1]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "seed-s3",
        "/adapters/repo-lora.gguf",
        "s3://inference-weights/adapters/repo-lora.gguf",
      ]);

      const adaptersList = await run(["adapters", "list", "--base-model", "qwen-spec", "--json"]);
      expect(adaptersList.code).toBe(0);
      expect(JSON.parse(adaptersList.out[0]!).adapters.length).toBe(1);

      const depCreate = await run([
        "deployments",
        "create",
        "--id",
        "dep-qwen-spec-lora",
        "--model",
        "qwen-spec",
        "--provider",
        "mac-standby",
        "--adapters",
        "repo-lora:0.8",
        "--json",
      ]);
      expect(depCreate.code).toBe(0);

      const resolvedRes = await fetchImpl("http://cp.local/internal/deployments/qwen-spec", {
        headers: { "x-internal-secret": internalSecret },
      });
      expect(resolvedRes.status).toBe(200);
      const resolvedJson = (await resolvedRes.json()) as {
        model: {
          engineConfig: {
            speculativeDecoding?: { mode: string; nMax?: number };
          };
        };
        loraAdapters: Array<{ id: string; s3Uri: string; scale: number }>;
      };
      expect(resolvedJson.model.engineConfig.speculativeDecoding?.mode).toBe("ngram-mod");
      expect(resolvedJson.loraAdapters).toEqual([
        {
          id: "repo-lora",
          s3Uri: "s3://inference-weights/adapters/repo-lora.gguf",
          scale: 0.8,
        },
      ]);

      // 3. Execute `ngpu adapt quantize` -> `neargpu-node-agent run-job`
      const quantRes = await run([
        "adapt",
        "quantize",
        "--id",
        "job-quant-cli",
        "--base-model",
        "qwen-spec",
        "--dataset",
        "s3://inference-weights/corpora/calib.txt",
        "--output-s3-uri",
        "s3://inference-weights/adapted/qwen-spec-imatrix.gguf",
        "--target-quant",
        "Q4_K_M",
        "--chunks",
        "8",
        "--allow-requantize",
        "--s3-endpoint-url",
        "https://127.0.0.1:9297",
        "--register-model",
        "qwen-spec-imatrix",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(quantRes.code).toBe(0);
      expect(spawned[2]!.cmd[0]).toBe("/usr/local/bin/neargpu-node-agent");
      expect(spawned[2]!.cmd[1]).toBe("run-job");
      const runJobPayload = JSON.parse(spawned[2]!.cmd[2]!) as {
        id: string;
        kind: string;
        baseS3Uri: string;
        targetQuant: string;
        params: { chunks: number; allowRequantize: boolean };
      };
      expect(runJobPayload.id).toBe("job-quant-cli");
      expect(runJobPayload.kind).toBe("imatrix-quantize");
      expect(runJobPayload.baseS3Uri).toBe("s3://inference-weights/qwen-4b.gguf");
      expect(runJobPayload.targetQuant).toBe("Q4_K_M");
      expect(runJobPayload.params).toEqual({
        chunks: 8,
        allowRequantize: true,
      });

      // 4. Execute `ngpu adapt finetune`
      const ftRes = await run([
        "adapt",
        "finetune",
        "--id",
        "job-ft-cli",
        "--base-model",
        "qwen-spec",
        "--dataset",
        "s3://inference-weights/corpora/train.txt",
        "--output-s3-uri",
        "s3://inference-weights/adapted/qwen-spec-ft.gguf",
        "--epochs",
        "2",
        "--learning-rate",
        "0.00001",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(ftRes.code).toBe(0);
      expect(JSON.parse(spawned[3]!.cmd[2]!)).toMatchObject({
        kind: "finetune",
        params: { epochs: 2, learningRate: 0.00001 },
      });

      // 5. Gate promotion (`ngpu adapt gate`) for both passing and failing candidates
      const baseScPath = join(tmp, "baseline.json");
      const passScPath = join(tmp, "candidate-pass.json");
      const failScPath = join(tmp, "candidate-fail.json");

      const makeSc = (runId: string, resolved: boolean) => ({
        runId,
        suite: "local-polyglot",
        harness: "agent-loop",
        modelId: "qwen-spec",
        gatewayUrl: "http://gw.local",
        startedAt: "2026-12-14T10:00:00.000Z",
        completedAt: "2026-12-14T10:01:00.000Z",
        totalTasks: 1,
        resolvedTasks: resolved ? 1 : 0,
        passRatePct: resolved ? 100 : 0,
        failureTaxonomy: {
          empty_patch: 0,
          apply_failed: 0,
          test_failed: resolved ? 0 : 1,
          timeout: 0,
          harness_error: 0,
        },
        telemetry: {
          eventsCount: 2,
          promptTokens: 500,
          completionTokens: 150,
          totalTokens: 650,
          avgTtftMs: resolved ? 140 : 200,
          maxColdStartMs: 400,
          totalGatewayLatencyMs: 900,
        },
        results: [
          {
            instanceId: "ts-1",
            language: "typescript",
            status: resolved ? "resolved" : "test_failed",
            resolved,
            modelPatch: "diff",
            durationMs: 300,
            turns: 1,
            graderOutput: "ok",
          },
        ],
      });

      await writeFile(baseScPath, JSON.stringify(makeSc("base", true)), "utf8");
      await writeFile(passScPath, JSON.stringify(makeSc("pass", true)), "utf8");
      await writeFile(failScPath, JSON.stringify(makeSc("fail", false)), "utf8");

      const gatePass = await run([
        "adapt",
        "gate",
        "--job-id",
        "job-quant-cli",
        "--baseline",
        baseScPath,
        "--candidate",
        passScPath,
        "--json",
      ]);
      expect(gatePass.code).toBe(0);
      expect(JSON.parse(gatePass.out[0]!).status).toBe("promoted");

      const gateFail = await run([
        "adapt",
        "gate",
        "--job-id",
        "job-ft-cli",
        "--baseline",
        baseScPath,
        "--candidate",
        failScPath,
        "--json",
      ]);
      expect(gateFail.code).toBe(1);
      expect(JSON.parse(gateFail.out[0]!).status).toBe("rejected");

      const promotedJobs = await run(["adapt", "jobs", "--status", "promoted", "--json"]);
      expect(promotedJobs.code).toBe(0);
      const jobsArr = JSON.parse(promotedJobs.out[0]!).jobs as Array<{
        id: string;
        status: string;
        candidateScorePct: number;
      }>;
      expect(jobsArr.map((j) => j.id)).toEqual(["job-quant-cli"]);
      expect(jobsArr[0]!.candidateScorePct).toBe(100);
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("registers gang:// Thunderbolt providers, pushes --engine mlx models, forwards --peer-addr/--rdma-device on node join, and displays fleet interconnect metadata", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-gang-"));
    const configPath = join(tmp, "config.json");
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
        internalSharedSecret: "internal-gang-sec",
        credentialsEncryptionSecret: "test-provider-encryption-secret!!",
      });

      const fetchImpl: typeof fetch = (async (input, init) => {
        const req = input instanceof Request ? input : new Request(String(input), init);
        const url = new URL(req.url);
        if (url.host === "gw.local" && url.pathname === "/internal/fleet") {
          return Response.json({
            workers: [
              {
                workerId: "wrk-gang-42",
                modelId: "qwen-72b-mlx",
                inFlight: 1,
                idleMs: 0,
                inferenceBaseUrl: "tunnel://wrk-gang-42",
              },
            ],
            standbyNodes: [
              {
                nodeId: "mac-studio-0",
                hostname: "mac-studio-0.local",
                vramMb: 65536,
                peerAddr: "169.254.10.1",
                rdmaDevice: "rdma_en2",
                rdmaCapable: true,
                busy: true,
                activeWorkerId: "wrk-gang-42",
              },
              {
                nodeId: "mac-studio-1",
                hostname: "mac-studio-1.local",
                vramMb: 65536,
                peerAddr: "169.254.10.2",
                rdmaCapable: false,
                busy: true,
                activeWorkerId: "wrk-gang-42",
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

      expect(
        (
          await run([
            "login",
            "--control-plane-url",
            "http://cp.local",
            "--gateway-url",
            "http://gw.local",
            "--cluster-token",
            "cluster-gang-tok",
            "--email",
            "gang@local.inference",
            "--password",
            "GangSecurePassword123!",
            "--sign-up",
          ])
        ).code,
      ).toBe(0);

      // 1. Register multi-Mac Thunderbolt gang provider
      const provRes = await run([
        "providers",
        "add",
        "--id",
        "tb-gang",
        "--name",
        "Thunderbolt 2-Mac Gang",
        "--kind",
        "remote-node",
        "--endpoint-url",
        "gang://mac-studio-0,mac-studio-1?transport=auto",
        "--json",
      ]);
      expect(provRes.code).toBe(0);

      // 2. Push MLX distributed model (`--engine mlx`, defaults format to `safetensors`)
      const mlxPush = await run([
        "models",
        "push",
        "--id",
        "qwen-72b-mlx",
        "--s3-uri",
        "s3://inference-weights/qwen-72b-mlx-4bit",
        "--engine",
        "mlx",
        "--vram-mb",
        "98304",
        "--skip-seed",
        "--json",
      ]);
      expect(mlxPush.code).toBe(0);
      const listedModels = await run(["models", "list", "--json"]);
      const modelsArr = JSON.parse(listedModels.out[0]!).models as Array<{
        id: string;
        engine: string;
        format: string;
        vramRequiredMb: number;
      }>;
      expect(modelsArr).toEqual([
        expect.objectContaining({
          id: "qwen-72b-mlx",
          engine: "mlx",
          format: "safetensors",
          vramRequiredMb: 98304,
        }),
      ]);

      // 3. Join standby Mac with Thunderbolt IP + TB5 RDMA device flags
      const joinRes = await run([
        "node",
        "join",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--node-id",
        "mac-studio-0",
        "--vram-mb",
        "65536",
        "--peer-addr",
        "169.254.10.1",
        "--rdma-device",
        "rdma_en2",
        "--once",
      ]);
      expect(joinRes.code).toBe(0);
      expect(spawned[0]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "standby",
        "--gateway-url",
        "http://gw.local",
        "--cluster-token",
        "cluster-gang-tok",
        "--node-id",
        "mac-studio-0",
        "--vram-mb",
        "65536",
        "--peer-addr",
        "169.254.10.1",
        "--rdma-device",
        "rdma_en2",
        "--once",
      ]);

      // 4. Verify human-readable `ngpu fleet` prints peerAddr and RDMA capability
      const fleetHuman = await run(["fleet"]);
      expect(fleetHuman.code).toBe(0);
      expect(
        fleetHuman.out.some(
          (line) =>
            line.includes("mac-studio-0") &&
            line.includes("peer=169.254.10.1") &&
            line.includes("rdma=rdma_en2") &&
            line.includes("worker=wrk-gang-42"),
        ),
      ).toBe(true);
      expect(
        fleetHuman.out.some(
          (line) =>
            line.includes("mac-studio-1") &&
            line.includes("peer=169.254.10.2") &&
            line.includes("rdma=none") &&
            line.includes("worker=wrk-gang-42"),
        ),
      ).toBe(true);
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("pushes MLX model directories, updates models in place with draft-dflash2 and --extra-arg, and deletes deployments and models", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-cli-mutations-"));
    const configPath = join(tmp, "config.json");
    const { db, pglite, close } = createDatabase({ databaseUrl: "memory://" });

    try {
      await bootstrapSchema(db, pglite);
      const internalSecret = "internal-mutations-sec";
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

      const fetchImpl: typeof fetch = (async (input, init) => {
        if (input instanceof Request) return await app.fetch(input);
        return await app.request(String(input), init);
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

      expect(
        (
          await run([
            "login",
            "--control-plane-url",
            "http://cp.local",
            "--gateway-url",
            "http://gw.local",
            "--email",
            "mut@local.inference",
            "--password",
            "MutSecurePassword123!",
            "--sign-up",
          ])
        ).code,
      ).toBe(0);

      expect(
        (
          await run([
            "providers",
            "add",
            "--id",
            "mac-standby",
            "--name",
            "Mac Standby Pool",
            "--kind",
            "remote-node",
          ])
        ).code,
      ).toBe(0);

      // 1. Push a multi-file MLX checkpoint folder (`--file <dir>/`) with repeatable `--extra-arg`
      const dirPush = await run([
        "models",
        "push",
        "--id",
        "qwen-mlx-dir",
        "--engine",
        "mlx",
        "--file",
        "/models/Qwen3-30B-MLX-4bit/",
        "--s3-uri",
        "s3://inference-weights/Qwen3-30B-MLX-4bit",
        "--vram-mb",
        "24576",
        "--extra-arg",
        "--temp",
        "--extra-arg",
        "0.2",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(dirPush.code).toBe(0);
      expect(spawned[0]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "seed-s3",
        "/models/Qwen3-30B-MLX-4bit/",
        "s3://inference-weights/Qwen3-30B-MLX-4bit",
      ]);

      // 2. Push a GGUF model + deployment, then update contextLength, draft-dflash2, draftSampling, and extraArgs in place
      expect(
        (
          await run([
            "models",
            "push",
            "--id",
            "qwen-coder",
            "--s3-uri",
            "s3://inference-weights/qwen-coder.gguf",
            "--skip-seed",
            "--context-length",
            "32768",
            "--json",
          ])
        ).code,
      ).toBe(0);

      expect(
        (
          await run([
            "deployments",
            "create",
            "--id",
            "dep-old",
            "--model",
            "qwen-coder",
            "--provider",
            "mac-standby",
            "--json",
          ])
        ).code,
      ).toBe(0);

      const updateRes = await run([
        "models",
        "update",
        "qwen-coder",
        "--context-length",
        "65536",
        "--spec-type",
        "draft-dflash2",
        "--spec-draft-file",
        "/models/dflash2.gguf",
        "--spec-draft-s3-uri",
        "s3://inference-weights/dflash2.gguf",
        "--spec-draft-max",
        "7",
        "--spec-draft-sampling",
        "probabilistic",
        "--extra-arg",
        "--reasoning-effort",
        "--extra-arg",
        "low",
        "--node-agent-bin",
        "/usr/local/bin/neargpu-node-agent",
        "--json",
      ]);
      expect(updateRes.code).toBe(0);
      expect(spawned[1]!.cmd).toEqual([
        "/usr/local/bin/neargpu-node-agent",
        "seed-s3",
        "/models/dflash2.gguf",
        "s3://inference-weights/dflash2.gguf",
      ]);

      const updatedPayload = JSON.parse(updateRes.out[0]!) as {
        id: string;
        model: {
          displayName: string;
          engineConfig: {
            contextLength: number;
            speculativeDecoding?: {
              mode: string;
              draftModelS3Uri?: string;
              nMax?: number;
              draftSampling?: string;
            };
            extraArgs?: string[];
          };
        };
      };
      expect(updatedPayload.id).toBe("qwen-coder");
      expect(updatedPayload.model.engineConfig.contextLength).toBe(65536);
      expect(updatedPayload.model.engineConfig.speculativeDecoding).toEqual({
        mode: "draft-dflash2",
        draftModelS3Uri: "s3://inference-weights/dflash2.gguf",
        nMax: 7,
        draftSampling: "probabilistic",
      });
      expect(updatedPayload.model.engineConfig.extraArgs).toEqual(["--reasoning-effort", "low"]);

      // Clearing speculativeDecoding and extraArgs via --clear-spec and --clear-extra-args, and switching --engine splash
      const clearRes = await run([
        "models",
        "update",
        "qwen-coder",
        "--engine",
        "splash",
        "--clear-spec",
        "--clear-extra-args",
        "--json",
      ]);
      expect(clearRes.code).toBe(0);
      const clearedModel = JSON.parse(clearRes.out[0]!).model as {
        engine: string;
        engineConfig: Record<string, unknown>;
      };
      expect(clearedModel.engine).toBe("splash");
      expect(clearedModel.engineConfig.speculativeDecoding).toBeUndefined();
      expect(clearedModel.engineConfig.extraArgs).toBeUndefined();

      // Push an explicit --engine splash GGUF model (defaults format to gguf) and clean up
      const splashPush = await run([
        "models",
        "push",
        "--id",
        "qwen4-splash",
        "--engine",
        "splash",
        "--s3-uri",
        "s3://inference-weights/qwen4.gguf",
        "--skip-seed",
        "--json",
      ]);
      expect(splashPush.code).toBe(0);
      const beforeDeleteList = JSON.parse((await run(["models", "list", "--json"])).out[0]!)
        .models as Array<{ id: string; engine: string; format: string }>;
      expect(beforeDeleteList.find((m) => m.id === "qwen4-splash")).toEqual(
        expect.objectContaining({ id: "qwen4-splash", engine: "splash", format: "gguf" }),
      );
      expect((await run(["models", "delete", "qwen4-splash", "--json"])).code).toBe(0);

      // 3. Delete deployment `dep-old`, then delete models `qwen-coder` and `qwen-mlx-dir`
      const delDep = await run(["deployments", "delete", "dep-old", "--json"]);
      expect(delDep.code).toBe(0);
      expect(JSON.parse(delDep.out[0]!)).toEqual({ id: "dep-old", deleted: true });

      const afterDelDep = await run(["deployments", "list", "--json"]);
      expect(JSON.parse(afterDelDep.out[0]!).deployments).toEqual([]);

      const delModel1 = await run(["models", "delete", "qwen-coder", "--json"]);
      expect(delModel1.code).toBe(0);
      expect(JSON.parse(delModel1.out[0]!)).toEqual({ id: "qwen-coder", deleted: true });

      const delModel2 = await run(["models", "delete", "qwen-mlx-dir"]);
      expect(delModel2.code).toBe(0);
      expect(delModel2.out[0]).toContain("Deleted model 'qwen-mlx-dir'");

      const remainingModels = await run(["models", "list", "--json"]);
      expect(JSON.parse(remainingModels.out[0]!).models).toEqual([]);
    } finally {
      await close();
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("default spawn reports exit codes, signals and missing binaries", async () => {
    const env = { PATH: process.env.PATH };
    expect(await defaultSpawnCommand({ cmd: ["sh", "-c", "exit 3"], env })).toBe(3);
    expect(await defaultSpawnCommand({ cmd: ["sh", "-c", "kill -TERM $$"], env })).toBe(143);
    expect(
      await defaultSpawnCommand({
        cmd: ["sh", "-c", 'test "$NGPU_SPAWN_PROBE" = ok'],
        env: { ...env, NGPU_SPAWN_PROBE: "ok" },
      }),
    ).toBe(0);
    await expect(
      defaultSpawnCommand({ cmd: ["neargpu-definitely-missing-binary"], env }),
    ).rejects.toThrow();
  });
});
