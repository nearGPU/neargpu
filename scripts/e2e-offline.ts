import {
  chmod,
  copyFile,
  mkdir,
  mkdtemp,
  readdir,
  rename,
  rm,
  stat,
  symlink,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { spawn, type Subprocess } from "bun";
import { runBenchmark } from "../packages/bench/src/index.ts";
import { runNgpuCli } from "../packages/cli/src/index.ts";

const MODEL_LOCAL_PATH = ".data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
const MODEL_S3_URI = "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
const SHARDED_DIR_MODEL_S3_URI = "s3://inference-weights/e2e/qwen-gang-sharded-dir";
const ADAPTED_MODEL_S3_URI = "s3://inference-weights/adapted/e2e-qwen-imatrix-q4_0.gguf";
const AWS_EMULATOR_URL = process.env.AWS_ENDPOINT_URL ?? "https://127.0.0.1:9297";
const CONTROL_PLANE_URL = "http://127.0.0.1:3001";
const GATEWAY_PUBLIC_URL = "http://127.0.0.1:8080";
const GATEWAY_CLUSTER_TOKEN = "e2e-cluster-token-secret-2026";
const INTERNAL_CONTROL_SECRET = "dev-internal-gateway-secret";
const IDLE_TIMEOUT_SEC = 10;
// The default folder, but as a full path. It ends up in the arguments of every engine that an
// emulated EC2 worker starts, which tells those engines from all others on this machine.
const EC2_WORKER_CACHE_DIR = resolve(".data/worker-cache");

function assert(cond: unknown, message: string): asserts cond {
  if (!cond) {
    throw new Error(`Assertion failed: ${message}`);
  }
}

async function waitForHttpOk(url: string, timeoutMs = 20_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {
      // retry
    }
    await Bun.sleep(250);
  }
  throw new Error(`Timed out waiting for ${url}`);
}

async function listEc2EnginePids(): Promise<string[]> {
  const processes = await Bun.$`ps -axww -o pid=,command=`.text();
  return processes
    .split("\n")
    .filter((line) => line.includes("llama-server") && line.includes(EC2_WORKER_CACHE_DIR))
    .map((line) => line.trim().split(" ")[0]!);
}

/** An empty fleet only means that the Gateway let go of the worker. GPU memory is free once the engine is gone. */
async function assertEc2EnginesGone() {
  const deadline = Date.now() + 10_000;
  let pids = await listEc2EnginePids();
  while (pids.length > 0 && Date.now() < deadline) {
    await Bun.sleep(250);
    pids = await listEc2EnginePids();
  }
  assert(
    pids.length === 0,
    `Expected no engine to outlive its EC2 worker, still running: ${pids.join(", ")}`,
  );
}

function collectSseTextContent(rawSse: string): string {
  let content = "";
  for (const line of rawSse.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed.startsWith("data:") || trimmed === "data: [DONE]") continue;
    try {
      const evt = JSON.parse(trimmed.slice(5).trim()) as {
        choices?: Array<{ delta?: { content?: string | null } }>;
      };
      const piece = evt.choices?.[0]?.delta?.content;
      if (piece) content += piece;
    } catch {
      // ignore non-JSON frame
    }
  }
  return content;
}

async function main() {
  const children: Subprocess[] = [];
  const cliTmpDir = await mkdtemp(join(tmpdir(), "neargpu-e2e-cli-"));
  const cliConfigPath = join(cliTmpDir, "config.json");

  const execNgpuJson = async <T>(args: string[]): Promise<T> => {
    const out: string[] = [];
    const err: string[] = [];
    const code = await runNgpuCli([...args, "--json"], {
      configPath: cliConfigPath,
      stdout: (l) => out.push(l),
      stderr: (l) => err.push(l),
      env: {
        PATH: process.env.PATH,
        HOME: process.env.HOME,
      },
    });
    assert(code === 0, `ngpu ${args.join(" ")} failed (exit=${code}): ${err.join("\n")}`);
    return JSON.parse(out.join("\n")) as T;
  };

  const cleanup = async () => {
    for (const proc of [...children].reverse()) {
      try {
        proc.kill("SIGTERM");
      } catch {
        // ignore
      }
    }
    // The reconciler and the standby nodes unload their engines before they exit.
    const giveUp = setTimeout(() => {
      for (const proc of children) proc.kill("SIGKILL");
    }, 20_000);
    await Promise.all(children.map((proc) => proc.exited));
    clearTimeout(giveUp);
    await rm(cliTmpDir, { recursive: true, force: true });
    const overflowBucketDir = ".data/s3-overflow/inference-weights";
    try {
      const entries = await readdir(overflowBucketDir);
      for (const name of entries) {
        if (
          name.startsWith("adapted__e2e-qwen-imatrix-q4_0.gguf.part.") ||
          name.startsWith("e2e__qwen-gang-sharded-dir.part.")
        ) {
          await rm(join(overflowBucketDir, name), { force: true });
        }
      }
    } catch {
      // ignore if overflow dir was not created
    }
  };

  process.on("SIGINT", async () => {
    await cleanup();
    process.exit(1);
  });

  try {
    console.log("==> [1/15] Seeding Qwen3-4B GGUF into aws/aws-emulator S3...");
    const seedProc = spawn({
      cmd: ["./target/debug/neargpu-node-agent", "seed-s3", MODEL_LOCAL_PATH, MODEL_S3_URI],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        AWS_REGION: "us-east-1",
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    const seedExit = await seedProc.exited;
    assert(seedExit === 0, `seed-s3 exited with code ${seedExit}`);

    console.log(
      "==> [2/15] Starting Portable Control Plane (Bun + Hono + Better Auth + Drizzle/PGlite)...",
    );
    const cpProc = spawn({
      cmd: ["bun", "apps/control-plane/src/server.ts"],
      env: {
        ...process.env,
        CONTROL_PLANE_PORT: "3001",
        DATABASE_URL: `memory://`,
        INTERNAL_CONTROL_SECRET,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        DEFAULT_MODEL_S3_URI: MODEL_S3_URI,
        DEFAULT_IDLE_TIMEOUT_SEC: String(IDLE_TIMEOUT_SEC),
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(cpProc);
    await waitForHttpOk(`${CONTROL_PLANE_URL}/health`);

    console.log("==> [3/15] Starting Rust Gateway (:8080/:8081) & Local EC2 Reconciler...");
    const gwProc = spawn({
      cmd: ["./target/debug/neargpu-gateway"],
      env: {
        ...process.env,
        CONTROL_PLANE_URL,
        INTERNAL_CONTROL_SECRET,
        GATEWAY_PUBLIC_CONTROL_URL: GATEWAY_PUBLIC_URL,
        GATEWAY_CLUSTER_TOKEN,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        S3_ENDPOINT_URL: AWS_EMULATOR_URL,
        IDLE_TIMEOUT_OVERRIDE_SEC: String(IDLE_TIMEOUT_SEC),
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(gwProc);
    await waitForHttpOk(`${GATEWAY_PUBLIC_URL}/health`);

    const recProc = spawn({
      cmd: ["./target/debug/neargpu-local-reconciler"],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        GATEWAY_CLUSTER_TOKEN,
        NODE_AGENT_BIN: "./target/debug/neargpu-node-agent",
        WORKER_CACHE_DIR: EC2_WORKER_CACHE_DIR,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(recProc);

    console.log(
      "==> [4/15] Authenticating `ngpu` CLI (`0600` config), verifying key lifecycle, and configuring standby-first, Thunderbolt gang, & speculative topologies...",
    );
    const unauthRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/models`);
    assert(unauthRes.status === 401, `Expected 401 without key, got ${unauthRes.status}`);

    await execNgpuJson([
      "login",
      "--control-plane-url",
      CONTROL_PLANE_URL,
      "--gateway-url",
      GATEWAY_PUBLIC_URL,
      "--cluster-token",
      GATEWAY_CLUSTER_TOKEN,
      "--email",
      `e2e-${Date.now()}@local.inference`,
      "--password",
      "e2e-test-password-123456!",
      "--name",
      "E2E Harness Operator",
      "--sign-up",
    ]);
    const cfgStat = await stat(cliConfigPath);
    assert(
      (cfgStat.mode & 0o777) === 0o600,
      `Expected 0600 config permissions, got ${(cfgStat.mode & 0o777).toString(8)}`,
    );

    const { id: apiKeyId, rawKey: apiKey } = await execNgpuJson<{
      id: string;
      rawKey: string;
    }>([
      "keys",
      "create",
      "--name",
      "e2e-opencode-key",
      "--models",
      "qwen-coder,qwen-hybrid,qwen-ngram,qwen-gang-mlx,qwen-gang-sharded-dir,qwen-splash-e2e",
    ]);
    console.log(`    Issued key via ngpu CLI: ${apiKey.slice(0, 14)}... (id=${apiKeyId})`);

    // Verify `ngpu keys create -> revoke` immediately blocks gateway authentication
    const tempKey = await execNgpuJson<{ id: string; rawKey: string }>([
      "keys",
      "create",
      "--name",
      "e2e-ephemeral-revoked-key",
      "--models",
      "qwen-coder",
    ]);
    await execNgpuJson(["keys", "revoke", tempKey.id]);
    const revokedModelsRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/models`, {
      headers: { Authorization: `Bearer ${tempKey.rawKey}` },
    });
    assert(
      revokedModelsRes.status === 401,
      `Expected 401 for revoked ngpu_sk_ key, got ${revokedModelsRes.status}`,
    );

    // Verify `ngpu models update` (`--context-length`, `--extra-arg`) and `ngpu deployments delete` / `ngpu models delete`
    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-ephemeral-catalog",
      "--name",
      "Ephemeral Catalog Mutation Check",
      "--s3-uri",
      MODEL_S3_URI,
      "--vram-mb",
      "3200",
      "--context-length",
      "16384",
      "--skip-seed",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-ephemeral-catalog",
      "--model",
      "qwen-ephemeral-catalog",
      "--provider",
      "local-aws-emulator",
    ]);
    const updatedCatalogModel = await execNgpuJson<{
      id: string;
      model: {
        engineConfig: {
          contextLength: number;
          extraArgs?: string[];
        };
      };
    }>([
      "models",
      "update",
      "qwen-ephemeral-catalog",
      "--context-length",
      "65536",
      "--extra-arg",
      "--reasoning-effort",
      "--extra-arg",
      "low",
    ]);
    assert(
      updatedCatalogModel.id === "qwen-ephemeral-catalog" &&
        updatedCatalogModel.model.engineConfig.contextLength === 65536 &&
        JSON.stringify(updatedCatalogModel.model.engineConfig.extraArgs) ===
          JSON.stringify(["--reasoning-effort", "low"]),
      `Expected updated contextLength=65536 and extraArgs on qwen-ephemeral-catalog, got ${JSON.stringify(updatedCatalogModel)}`,
    );
    const delEphemeralDep = await execNgpuJson<{ id: string; deleted: boolean }>([
      "deployments",
      "delete",
      "dep-qwen-ephemeral-catalog",
    ]);
    assert(delEphemeralDep.deleted, "Expected dep-qwen-ephemeral-catalog deletion");
    const delEphemeralModel = await execNgpuJson<{ id: string; deleted: boolean }>([
      "models",
      "delete",
      "qwen-ephemeral-catalog",
    ]);
    assert(delEphemeralModel.deleted, "Expected qwen-ephemeral-catalog deletion");
    const modelsAfterDelete = await execNgpuJson<{ models: Array<{ id: string }> }>([
      "models",
      "list",
    ]);
    assert(
      !modelsAfterDelete.models.some((m) => m.id === "qwen-ephemeral-catalog"),
      "Expected deleted qwen-ephemeral-catalog to be absent from catalog",
    );

    // Register hybrid `remote-node` -> `local-aws-emulator` failover deployment via `ngpu` CLI
    await execNgpuJson([
      "providers",
      "add",
      "--id",
      "mac-standby-e2e",
      "--name",
      "E2E Standby Metal Pool",
      "--kind",
      "remote-node",
    ]);
    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-hybrid",
      "--name",
      "Qwen3 4B Hybrid Standby + Cloud Failover",
      "--s3-uri",
      MODEL_S3_URI,
      "--vram-mb",
      "3200",
      "--skip-seed",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-hybrid",
      "--model",
      "qwen-hybrid",
      "--provider",
      "mac-standby-e2e",
      "--fallback-providers",
      "local-aws-emulator",
      "--max-replicas",
      "2",
      "--max-concurrent",
      "2",
      "--idle-timeout",
      String(IDLE_TIMEOUT_SEC),
    ]);

    // Register zero-draft N-gram speculative decoding model (`--spec-type ngram-mod`) via `ngpu models push`
    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-ngram",
      "--name",
      "Qwen3 4B N-Gram Speculative Decoding",
      "--s3-uri",
      MODEL_S3_URI,
      "--vram-mb",
      "3200",
      "--skip-seed",
      "--spec-type",
      "ngram-mod",
      "--spec-ngram-min",
      "16",
      "--spec-ngram-max",
      "48",
      "--spec-ngram-match",
      "12",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-ngram",
      "--model",
      "qwen-ngram",
      "--provider",
      "mac-standby-e2e",
      "--fallback-providers",
      "local-aws-emulator",
      "--max-replicas",
      "1",
      "--max-concurrent",
      "2",
      "--idle-timeout",
      String(IDLE_TIMEOUT_SEC),
    ]);

    // Register multi-Mac Thunderbolt gang provider (`gang://e2e-gang-mac-0,e2e-gang-mac-1?transport=auto`),
    // a 48 GiB (`49152` MiB) `--engine mlx` model (larger than any single 32 GiB node!), and EC2 cloud failover
    await execNgpuJson([
      "providers",
      "add",
      "--id",
      "gang-tb-e2e",
      "--name",
      "E2E Two-Mac Thunderbolt Gang",
      "--kind",
      "remote-node",
      "--endpoint-url",
      "gang://e2e-gang-mac-0,e2e-gang-mac-1?transport=auto",
    ]);
    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-gang-mlx",
      "--name",
      "Qwen3 Distributed MLX Gang (48 GiB Pooled VRAM)",
      "--s3-uri",
      MODEL_S3_URI,
      "--engine",
      "mlx",
      "--vram-mb",
      "49152",
      "--skip-seed",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-gang-mlx",
      "--model",
      "qwen-gang-mlx",
      "--provider",
      "gang-tb-e2e",
      "--fallback-providers",
      "local-aws-emulator",
      "--max-replicas",
      "1",
      "--max-concurrent",
      "2",
      "--idle-timeout",
      String(IDLE_TIMEOUT_SEC),
    ]);

    const unauthFleetRes = await fetch(`${GATEWAY_PUBLIC_URL}/internal/fleet`);
    assert(
      unauthFleetRes.status === 401,
      `Expected 401 on /internal/fleet without x-cluster-token, got ${unauthFleetRes.status}`,
    );
    const unauthTunnelRes = await fetch(`${GATEWAY_PUBLIC_URL}/internal/tunnel`);
    assert(
      unauthTunnelRes.status === 401,
      `Expected 401 on /internal/tunnel without x-cluster-token, got ${unauthTunnelRes.status}`,
    );
    const unauthOverflowRes = await fetch(
      `${GATEWAY_PUBLIC_URL}/internal/s3-overflow/inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf.part.00016`,
    );
    assert(
      unauthOverflowRes.status === 401,
      `Expected 401 on /internal/s3-overflow without x-cluster-token, got ${unauthOverflowRes.status}`,
    );

    const fleetBefore = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: unknown[];
    }>(["fleet"]);
    assert(
      fleetBefore.workers.length === 0,
      `Expected 0 warm workers initially, found ${fleetBefore.workers.length}`,
    );
    console.log("    Verified initial scale = 0 (zero active GPU workers).");

    console.log(
      "==> [5/15] Sending Cold-Start Streaming Tool-Call Request (Scale 0 -> 1 via aws-emulator EC2 + S3)...",
    );
    const t0 = performance.now();
    const streamRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-coder",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "system",
            content: "You are a coding assistant. Always call tools when asked to inspect files.",
          },
          {
            role: "user",
            content: "Call read_file on Cargo.toml right now.",
          },
        ],
        tools: [
          {
            type: "function",
            function: {
              name: "read_file",
              description: "Read a file from the workspace",
              parameters: {
                type: "object",
                properties: {
                  path: { type: "string" },
                },
                required: ["path"],
              },
            },
          },
        ],
        tool_choice: "auto",
      }),
    });
    assert(streamRes.ok, `Cold-start chat completion failed: ${streamRes.status}`);
    const rawSse = await streamRes.text();
    const coldTotalMs = Math.round(performance.now() - t0);

    const sawKeepalive = rawSse.includes(": keepalive");
    let assembledToolName = "";
    let assembledToolArgs = "";
    let assembledContent = "";
    for (const line of rawSse.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed.startsWith("data:") || trimmed === "data: [DONE]") continue;
      try {
        const evt = JSON.parse(trimmed.slice(5).trim()) as {
          choices?: Array<{
            delta?: {
              content?: string | null;
              tool_calls?: Array<{
                function?: { name?: string; arguments?: string };
              }>;
            };
          }>;
        };
        const delta = evt.choices?.[0]?.delta;
        if (delta?.content) assembledContent += delta.content;
        const tc = delta?.tool_calls?.[0]?.function;
        if (tc?.name) assembledToolName += tc.name;
        if (tc?.arguments) assembledToolArgs += tc.arguments;
      } catch {
        // ignore malformed chunk
      }
    }

    const sawToolCall =
      assembledToolName === "read_file" && assembledToolArgs.includes("Cargo.toml");
    console.log(
      `    Cold-start stream completed in ${coldTotalMs}ms (keepalive=${sawKeepalive}, tool=${assembledToolName}(${assembledToolArgs}))`,
    );
    assert(sawKeepalive, "Expected SSE `: keepalive` comment during cold start");
    assert(
      sawToolCall,
      `Expected structured tool call read_file(Cargo.toml), got tool=${assembledToolName} args=${assembledToolArgs} content=${assembledContent}`,
    );

    const fleetWarm = await execNgpuJson<{
      workers: Array<{ workerId: string; providerInstanceId: string }>;
    }>(["fleet"]);
    assert(fleetWarm.workers.length === 1, "Expected 1 warm worker after cold start");
    console.log(
      `    Active Worker: ${fleetWarm.workers[0]!.workerId} (EC2 ${fleetWarm.workers[0]!.providerInstanceId})`,
    );
    assert(
      (await listEc2EnginePids()).length > 0,
      "Expected to find the running engine of the warm EC2 worker",
    );

    console.log("==> [6/15] Sending Warm Follow-Up Request (Sticky KV Prefix Routing)...");
    const tWarm = performance.now();
    const warmRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-coder",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word READY and nothing else.",
          },
        ],
      }),
    });
    assert(warmRes.ok, `Warm completion failed: ${warmRes.status}`);
    const warmJson = (await warmRes.json()) as {
      choices: Array<{ message: { content: string } }>;
    };
    const warmMs = Math.round(performance.now() - tWarm);
    console.log(
      `    Warm response in ${warmMs}ms: "${warmJson.choices[0]?.message.content.trim()}"`,
    );

    console.log("==> [7/15] Running real `opencode` CLI harness against private gateway...");
    const ocTmpHome = "/tmp/neargpu-opencode-home";
    const ocWorkdir = "/tmp/neargpu-opencode-work";
    await Bun.$`mkdir -p ${ocTmpHome} ${ocWorkdir}`.quiet();
    await Bun.write(`${ocWorkdir}/opencode.json`, await Bun.file("opencode.json").text());
    const ocProc = spawn({
      cmd: [
        "/opt/homebrew/bin/opencode",
        "run",
        "-m",
        "neargpu/qwen-coder",
        "Reply with the single word PONG and do not call any tools.",
      ],
      cwd: ocWorkdir,
      env: {
        PATH: process.env.PATH ?? "/opt/homebrew/bin:/usr/bin:/bin",
        HOME: ocTmpHome,
        NGPU_API_KEY: apiKey,
      },
      stdin: "ignore",
      stdout: "pipe",
      stderr: "pipe",
    });
    const ocTimer = setTimeout(() => {
      try {
        ocProc.kill("SIGTERM");
      } catch {
        // ignore
      }
    }, 60_000);
    const [ocStdout, ocStderr, ocExit] = await Promise.all([
      new Response(ocProc.stdout).text(),
      new Response(ocProc.stderr).text(),
      ocProc.exited,
    ]);
    clearTimeout(ocTimer);
    console.log(`    OpenCode CLI exit=${ocExit}, output="${ocStdout.trim()}"`);
    if (ocExit !== 0) {
      console.warn(`    OpenCode stderr: ${ocStderr}`);
    }
    assert(ocExit === 0 && ocStdout.toUpperCase().includes("PONG"), "OpenCode CLI run failed");

    console.log(
      "==> [8/15] Running offline `@neargpu/bench` (`local-polyglot`, TS + Rust) baseline against live Metal worker...",
    );
    const baselineScorecardPath = join(cliTmpDir, "baseline-scorecard.json");
    const benchOutDir = await mkdtemp(join(tmpdir(), "neargpu-e2e-bench-"));
    try {
      const benchRes = await runBenchmark({
        suite: "local-polyglot",
        harness: "agent-loop",
        modelId: "qwen-coder",
        gatewayUrl: GATEWAY_PUBLIC_URL,
        controlPlaneUrl: CONTROL_PLANE_URL,
        outputDir: benchOutDir,
        timeoutMs: 120_000,
        maxTurns: 8,
      });
      console.log(
        `    Benchmark Scorecard: ${benchRes.scorecard.resolvedTasks}/${benchRes.scorecard.totalTasks} resolved (${benchRes.scorecard.passRatePct}%) | promptTokens=${benchRes.scorecard.telemetry.promptTokens} completionTokens=${benchRes.scorecard.telemetry.completionTokens} avgTtft=${benchRes.scorecard.telemetry.avgTtftMs}ms`,
      );
      for (const r of benchRes.scorecard.results) {
        console.log(
          `      - ${r.instanceId} (${r.language}): status=${r.status} turns=${r.turns} duration=${r.durationMs}ms`,
        );
      }
      assert(
        benchRes.scorecard.totalTasks === 2,
        `Expected 2 local-polyglot tasks, got ${benchRes.scorecard.totalTasks}`,
      );
      assert(
        benchRes.scorecard.resolvedTasks >= 1,
        `Expected at least 1 local-polyglot task resolved by Qwen3-4B, got ${benchRes.scorecard.resolvedTasks}/2`,
      );
      assert(
        benchRes.scorecard.telemetry.promptTokens > 0 &&
          benchRes.scorecard.telemetry.completionTokens > 0 &&
          benchRes.scorecard.telemetry.avgTtftMs > 0,
        `Expected non-zero streamed benchmark telemetry, got ${JSON.stringify(benchRes.scorecard.telemetry)}`,
      );
      assert(
        await Bun.file(benchRes.predictionsPath).exists(),
        "Expected predictions.jsonl to exist",
      );
      assert(await Bun.file(benchRes.scorecardMdPath).exists(), "Expected scorecard.md to exist");
      await copyFile(benchRes.scorecardJsonPath, baselineScorecardPath);
    } finally {
      await rm(benchOutDir, { recursive: true, force: true });
    }

    console.log(
      `==> [9/15] Waiting ${IDLE_TIMEOUT_SEC + 4}s for primary EC2 Idle Scale-to-Zero Reaper...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);

    const fleetAfterEc2 = await execNgpuJson<{ workers: unknown[] }>(["fleet"]);
    assert(
      fleetAfterEc2.workers.length === 0,
      `Expected 0 workers after idle scale-down, found ${fleetAfterEc2.workers.length}`,
    );
    await assertEc2EnginesGone();

    console.log(
      "==> [10/15] Joining `neargpu-node-agent standby` via `ngpu node join` (/internal/tunnel), streaming Metal inference & N-gram speculative decoding...",
    );
    const standbyProc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-mac-standby",
        "--vram-mb",
        "32768",
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(standbyProc);

    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        standbyNodes: Array<{ nodeId: string; busy: boolean }>;
      }>(["fleet"]);
      if (snap.standbyNodes.some((n) => n.nodeId === "e2e-mac-standby")) {
        break;
      }
      await Bun.sleep(200);
    }
    const standbyIdleSnap = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      standbyIdleSnap.standbyNodes.length === 1 &&
        !standbyIdleSnap.standbyNodes[0]!.busy &&
        standbyIdleSnap.workers.length === 0,
      `Expected 1 idle standby node and 0 active workers before request, got ${JSON.stringify(standbyIdleSnap)}`,
    );

    const tunnelStreamRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-hybrid",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word TUNNEL_READY and nothing else.",
          },
        ],
      }),
    });
    assert(
      tunnelStreamRes.ok,
      `Standby tunnel streaming completion failed: ${tunnelStreamRes.status}`,
    );
    const tunnelRawSse = await tunnelStreamRes.text();
    const tunnelText = collectSseTextContent(tunnelRawSse);
    console.log(`    Standby WebSocket tunnel streamed response: "${tunnelText.trim()}"`);
    assert(
      tunnelText.toUpperCase().includes("TUNNEL_READY"),
      `Expected TUNNEL_READY over WebSocket tunnel, got "${tunnelText}"`,
    );

    const standbyActiveSnap = await execNgpuJson<{
      workers: Array<{
        workerId: string;
        providerId: string;
        inferenceBaseUrl: string;
      }>;
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      standbyActiveSnap.workers.length === 1 &&
        standbyActiveSnap.workers[0]!.providerId === "mac-standby-e2e" &&
        standbyActiveSnap.workers[0]!.inferenceBaseUrl.startsWith("tunnel://"),
      `Expected active tunnel:// worker on mac-standby-e2e, got ${JSON.stringify(standbyActiveSnap)}`,
    );
    assert(
      standbyActiveSnap.standbyNodes[0]?.busy === true,
      "Expected standby node busy=true while warm",
    );

    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 3}s for standby StopEngine idle unload (returning to 0 MB GPU while keeping WS connected)...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 3) * 1000);

    const standbyStoppedSnap = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      standbyStoppedSnap.workers.length === 0 &&
        standbyStoppedSnap.standbyNodes.length === 1 &&
        standbyStoppedSnap.standbyNodes[0]!.busy === false,
      `Expected standby engine unloaded (workers=0, busy=false), got ${JSON.stringify(standbyStoppedSnap)}`,
    );

    // Live zero-draft N-gram speculative decoding (`--spec-type ngram-mod`) on Metal + candidate benchmark scorecard
    console.log(
      "    Waking `qwen-ngram` (`--spec-type ngram-mod`) on Metal standby worker & capturing candidate benchmark scorecard...",
    );
    const ngramStreamRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-ngram",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Repeat this exact line verbatim: SPECULATIVE_NGRAM_METAL_READY",
          },
        ],
      }),
    });
    assert(
      ngramStreamRes.ok,
      `N-gram speculative streaming completion failed: ${ngramStreamRes.status}`,
    );
    const ngramText = collectSseTextContent(await ngramStreamRes.text());
    console.log(`    Speculative ngram-mod Metal streamed response: "${ngramText.trim()}"`);
    assert(
      ngramText.toUpperCase().includes("SPECULATIVE_NGRAM_METAL_READY"),
      `Expected SPECULATIVE_NGRAM_METAL_READY from ngram-mod Metal worker, got "${ngramText}"`,
    );

    const candidateScorecardPath = join(cliTmpDir, "candidate-scorecard.json");
    const candBenchDir = await mkdtemp(join(tmpdir(), "neargpu-e2e-bench-cand-"));
    try {
      const candBenchRes = await runBenchmark({
        suite: "local-polyglot",
        harness: "agent-loop",
        modelId: "qwen-ngram",
        gatewayUrl: GATEWAY_PUBLIC_URL,
        controlPlaneUrl: CONTROL_PLANE_URL,
        outputDir: candBenchDir,
        timeoutMs: 120_000,
        maxTurns: 8,
      });
      console.log(
        `    Speculative Candidate Scorecard: ${candBenchRes.scorecard.resolvedTasks}/${candBenchRes.scorecard.totalTasks} resolved (${candBenchRes.scorecard.passRatePct}%) | avgTtft=${candBenchRes.scorecard.telemetry.avgTtftMs}ms`,
      );
      await copyFile(candBenchRes.scorecardJsonPath, candidateScorecardPath);
    } finally {
      await rm(candBenchDir, { recursive: true, force: true });
    }

    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 3}s for speculative standby StopEngine idle unload...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 3) * 1000);
    const afterNgramIdle = await execNgpuJson<{ workers: unknown[] }>(["fleet"]);
    assert(
      afterNgramIdle.workers.length === 0,
      `Expected 0 active workers after ngram idle unload, got ${afterNgramIdle.workers.length}`,
    );

    console.log(
      "==> [11/15] Verifying explicit multi-provider targeting (`GET /v1/models`, `model@provider`, `x-ngpu-provider`, and provider-pinned `ngpu_sk_...` key)...",
    );
    const modelsListRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/models`, {
      headers: { Authorization: `Bearer ${apiKey}` },
    });
    assert(modelsListRes.ok, `GET /v1/models failed with ${modelsListRes.status}`);
    const modelsListBody = (await modelsListRes.json()) as {
      data: Array<{ id: string }>;
    };
    const advertisedModelIds = modelsListBody.data.map((m) => m.id);
    assert(
      advertisedModelIds.includes("qwen-hybrid") &&
        advertisedModelIds.includes("qwen-hybrid@mac-standby-e2e") &&
        advertisedModelIds.includes("qwen-hybrid@local-aws-emulator"),
      `Expected qwen-hybrid and provider-qualified targets in GET /v1/models, got ${JSON.stringify(advertisedModelIds)}`,
    );

    const pinnedEc2Key = await execNgpuJson<{
      id: string;
      providerId: string | null;
      rawKey: string;
    }>([
      "keys",
      "create",
      "--name",
      "e2e-pinned-ec2-harness-key",
      "--models",
      "qwen-hybrid",
      "--provider",
      "local-aws-emulator",
    ]);
    assert(
      pinnedEc2Key.providerId === "local-aws-emulator",
      `Expected providerId=local-aws-emulator on pinned key, got ${JSON.stringify(pinnedEc2Key)}`,
    );

    // 1. Wake `qwen-hybrid@mac-standby-e2e` over `/internal/tunnel`
    const explicitMacRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-hybrid@mac-standby-e2e",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word TARGET_MAC_OK and nothing else.",
          },
        ],
      }),
    });
    assert(
      explicitMacRes.ok,
      `Explicit qwen-hybrid@mac-standby-e2e failed: ${explicitMacRes.status}`,
    );
    const explicitMacJson = (await explicitMacRes.json()) as {
      choices: Array<{ message: { content: string } }>;
    };
    const explicitMacReply = explicitMacJson.choices[0]?.message.content.trim() ?? "";
    console.log(`    qwen-hybrid@mac-standby-e2e response: "${explicitMacReply}"`);
    assert(
      explicitMacReply.toUpperCase().includes("TARGET_MAC_OK"),
      `Expected TARGET_MAC_OK from mac-standby-e2e, got "${explicitMacReply}"`,
    );

    // 2. While `mac-standby-e2e` is warm, send bare `qwen-hybrid` using the EC2-pinned key ->
    //    must isolate worker pools and wake a second concurrent worker on `local-aws-emulator`!
    const pinnedEc2Res = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${pinnedEc2Key.rawKey}`,
      },
      body: JSON.stringify({
        model: "qwen-hybrid",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word PINNED_EC2_OK and nothing else.",
          },
        ],
      }),
    });
    assert(pinnedEc2Res.ok, `Pinned EC2 key completion failed: ${pinnedEc2Res.status}`);
    const pinnedEc2Json = (await pinnedEc2Res.json()) as {
      choices: Array<{ message: { content: string } }>;
    };
    const pinnedEc2Reply = pinnedEc2Json.choices[0]?.message.content.trim() ?? "";
    console.log(`    Pinned EC2 key (bare qwen-hybrid) response: "${pinnedEc2Reply}"`);
    assert(
      pinnedEc2Reply.toUpperCase().includes("PINNED_EC2_OK"),
      `Expected PINNED_EC2_OK from pinned EC2 key, got "${pinnedEc2Reply}"`,
    );

    const dualProviderFleet = await execNgpuJson<{
      workers: Array<{
        workerId: string;
        modelId: string;
        providerId: string;
        inferenceBaseUrl: string;
      }>;
    }>(["fleet"]);
    const activeProviderIds = dualProviderFleet.workers
      .filter((w) => w.modelId === "qwen-hybrid")
      .map((w) => w.providerId)
      .sort();
    assert(
      activeProviderIds.length === 2 &&
        activeProviderIds[0] === "local-aws-emulator" &&
        activeProviderIds[1] === "mac-standby-e2e",
      `Expected concurrent warm workers on both local-aws-emulator and mac-standby-e2e, got ${JSON.stringify(dualProviderFleet.workers)}`,
    );
    console.log(
      `    Verified 2 isolated concurrent workers for qwen-hybrid: ${activeProviderIds.join(" + ")}`,
    );

    // 3. Verify `x-ngpu-provider` overrides key pin and `qwen-hybrid@local-aws-emulator` hits warm EC2 worker
    const headerOverrideRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${pinnedEc2Key.rawKey}`,
        "x-ngpu-provider": "mac-standby-e2e",
      },
      body: JSON.stringify({
        model: "qwen-hybrid",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word HEADER_MAC_OK.",
          },
        ],
      }),
    });
    assert(headerOverrideRes.ok, `x-ngpu-provider override failed: ${headerOverrideRes.status}`);

    const explicitEc2Res = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-hybrid@local-aws-emulator",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word INLINE_EC2_OK.",
          },
        ],
      }),
    });
    assert(
      explicitEc2Res.ok,
      `qwen-hybrid@local-aws-emulator warm hit failed: ${explicitEc2Res.status}`,
    );

    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 4}s for both targeted workers (standby tunnel + EC2) to scale down to zero...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);
    const afterDualTargetIdle = await execNgpuJson<{ workers: unknown[] }>(["fleet"]);
    assert(
      afterDualTargetIdle.workers.length === 0,
      `Expected 0 active workers after dual-provider idle unload, got ${afterDualTargetIdle.workers.length}`,
    );
    await assertEc2EnginesGone();

    console.log(
      "==> [12/15] Disconnecting standby node & verifying automatic failover to `local-aws-emulator` EC2 + `worker_leases` persistence...",
    );
    standbyProc.kill("SIGTERM");
    await standbyProc.exited;
    for (let i = 0; i < 30; i += 1) {
      const snap = await execNgpuJson<{ standbyNodes: unknown[] }>(["fleet"]);
      if (snap.standbyNodes.length === 0) break;
      await Bun.sleep(150);
    }
    const disconnectedSnap = await execNgpuJson<{ standbyNodes: unknown[] }>(["fleet"]);
    assert(
      disconnectedSnap.standbyNodes.length === 0,
      "Expected 0 standby nodes after disconnecting standby daemon",
    );

    const failoverRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-hybrid",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word FAILOVER_READY and nothing else.",
          },
        ],
      }),
    });
    assert(failoverRes.ok, `Failover streaming completion failed: ${failoverRes.status}`);
    const failoverText = collectSseTextContent(await failoverRes.text());
    console.log(`    Failover EC2 streamed response: "${failoverText.trim()}"`);
    assert(
      failoverText.toUpperCase().includes("FAILOVER_READY"),
      `Expected FAILOVER_READY after failing over to local-aws-emulator, got "${failoverText}"`,
    );

    const failoverFleet = await execNgpuJson<{
      workers: Array<{
        workerId: string;
        providerId: string;
        inferenceBaseUrl: string;
      }>;
    }>(["fleet"]);
    assert(
      failoverFleet.workers.length === 1 &&
        failoverFleet.workers[0]!.providerId === "local-aws-emulator" &&
        failoverFleet.workers[0]!.inferenceBaseUrl.startsWith("http://"),
      `Expected fallback worker on local-aws-emulator, got ${JSON.stringify(failoverFleet)}`,
    );

    const activeLeasesRes = (await (
      await fetch(`${CONTROL_PLANE_URL}/internal/leases`, {
        headers: { "x-internal-secret": INTERNAL_CONTROL_SECRET },
      })
    ).json()) as { leases: Array<{ workerId: string; providerId: string }> };
    assert(
      activeLeasesRes.leases.length === 1 &&
        activeLeasesRes.leases[0]!.providerId === "local-aws-emulator",
      `Expected 1 persisted worker_lease for fallback EC2 worker, got ${JSON.stringify(activeLeasesRes)}`,
    );

    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 4}s for fallback EC2 worker scale-to-zero & worker_leases cleanup...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);

    const finalFleet = await execNgpuJson<{ workers: unknown[] }>(["fleet"]);
    assert(
      finalFleet.workers.length === 0,
      `Expected 0 workers after final idle scale-down, found ${finalFleet.workers.length}`,
    );
    await assertEc2EnginesGone();

    const finalLeasesRes = (await (
      await fetch(`${CONTROL_PLANE_URL}/internal/leases`, {
        headers: { "x-internal-secret": INTERNAL_CONTROL_SECRET },
      })
    ).json()) as { leases: unknown[] };
    assert(
      finalLeasesRes.leases.length === 0,
      `Expected 0 persisted worker_leases after idle termination, got ${JSON.stringify(finalLeasesRes)}`,
    );

    const hybridUsage = await execNgpuJson<{
      events: number;
      promptTokens: number;
      completionTokens: number;
      avgTtftMs: number | null;
      avgPromptTokPerSec: number | null;
      avgGenerationTokPerSec: number | null;
      engines: string[];
    }>(["usage", "--model", "qwen-hybrid"]);
    assert(
      hybridUsage.events === 6 &&
        hybridUsage.promptTokens > 0 &&
        hybridUsage.completionTokens > 0 &&
        (hybridUsage.avgTtftMs ?? 0) > 0 &&
        (hybridUsage.avgPromptTokPerSec ?? 0) > 0 &&
        (hybridUsage.avgGenerationTokPerSec ?? 0) > 0 &&
        hybridUsage.engines.includes("llama-server"),
      `Expected 6 usage events for qwen-hybrid with llama-server engine and tok/s telemetry, got ${JSON.stringify(hybridUsage)}`,
    );

    const keyUsageData = (await (
      await fetch(
        `${CONTROL_PLANE_URL}/api/v1/usage?apiKeyId=${encodeURIComponent(apiKeyId)}&limit=50`,
      )
    ).json()) as {
      usage: Array<{
        providerId: string | null;
        engine: string | null;
        promptTokens: number;
        completionTokens: number;
        promptTokPerSec: number;
        generationTokPerSec: number;
        ttftMs: number;
        coldStartMs: number;
      }>;
    };
    assert(
      keyUsageData.usage.length >= 5,
      `Expected >=5 usage events for primary key, got ${keyUsageData.usage.length}`,
    );
    const coldStreamEvent = keyUsageData.usage.find((u) => u.coldStartMs > 0 && u.ttftMs > 0);
    assert(
      coldStreamEvent !== undefined &&
        coldStreamEvent.engine === "llama-server" &&
        typeof coldStreamEvent.providerId === "string" &&
        coldStreamEvent.providerId.length > 0 &&
        coldStreamEvent.promptTokens > 0 &&
        coldStreamEvent.completionTokens > 0 &&
        coldStreamEvent.ttftMs > 0,
      `Expected non-zero promptTokens, completionTokens, engine, providerId, and ttftMs on cold-start SSE event`,
    );
    const nonStreamLlamaEvent = keyUsageData.usage.find(
      (u) => u.engine === "llama-server" && u.ttftMs === 0,
    );
    assert(
      nonStreamLlamaEvent !== undefined && nonStreamLlamaEvent.promptTokens > 0,
      `Expected non-streaming llama-server usage event to record ttftMs === 0, got ${JSON.stringify(keyUsageData.usage)}`,
    );

    console.log(
      "==> [13/15] Verifying Rank 0 single-node VRAM OOM-guard failover, directory tar `seed-s3` + networked `/internal/s3-overflow` pull without local `.data/s3-overflow/` access, two-node sharded `gang://` execution, atomic idle unload & follower disconnect fencing...",
    );
    // 13A. First join two 32 GiB (`32768` MiB) gang nodes WITHOUT `MLX_DISTRIBUTED_BIN` and request
    //      48 GiB (`49152` MiB) unsharded GGUF `qwen-gang-mlx` -> Rank 0's VRAM OOM guard must refuse
    //      unsharded overload, fence both standby nodes back to `busy: false`, and fail over cleanly
    //      to `local-aws-emulator`!
    const oomGangMac0Proc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-gang-mac-0",
        "--vram-mb",
        "32768",
        "--peer-addr",
        "127.0.0.1",
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(oomGangMac0Proc);

    const oomGangMac1Proc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-gang-mac-1",
        "--vram-mb",
        "32768",
        "--peer-addr",
        "127.0.0.1",
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(oomGangMac1Proc);

    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        standbyNodes: Array<{ nodeId: string }>;
      }>(["fleet"]);
      const ids = snap.standbyNodes.map((n) => n.nodeId);
      if (ids.includes("e2e-gang-mac-0") && ids.includes("e2e-gang-mac-1")) {
        break;
      }
      await Bun.sleep(200);
    }

    const oomGuardFailoverRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-gang-mlx",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word OOM_GUARD_FAILOVER_OK and nothing else.",
          },
        ],
      }),
    });
    assert(
      oomGuardFailoverRes.ok,
      `Rank 0 OOM-guard failover streaming completion failed: ${oomGuardFailoverRes.status}`,
    );
    const oomGuardText = collectSseTextContent(await oomGuardFailoverRes.text());
    console.log(`    Rank 0 OOM-guard failover EC2 streamed response: "${oomGuardText.trim()}"`);
    assert(
      oomGuardText.toUpperCase().includes("OOM_GUARD_FAILOVER_OK"),
      `Expected OOM_GUARD_FAILOVER_OK after Rank 0 OOM-guard cloud failover, got "${oomGuardText}"`,
    );

    const oomGuardFleet = await execNgpuJson<{
      workers: Array<{ workerId: string; providerId: string }>;
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      oomGuardFleet.workers.length === 1 &&
        oomGuardFleet.workers[0]!.providerId === "local-aws-emulator" &&
        oomGuardFleet.standbyNodes.length === 2 &&
        oomGuardFleet.standbyNodes.every((n) => !n.busy),
      `Expected Rank 0 OOM guard to leave both 32 GiB gang nodes busy=false and serve on local-aws-emulator, got ${JSON.stringify(oomGuardFleet)}`,
    );

    oomGangMac0Proc.kill("SIGTERM");
    oomGangMac1Proc.kill("SIGTERM");
    await Promise.all([oomGangMac0Proc.exited, oomGangMac1Proc.exited]);
    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 4}s for OOM-guard fallback EC2 worker to scale back to zero...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);
    const afterOomIdle = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: unknown[];
    }>(["fleet"]);
    assert(
      afterOomIdle.workers.length === 0 && afterOomIdle.standbyNodes.length === 0,
      `Expected 0 workers and 0 standby nodes after OOM-guard failover cleanup, got ${JSON.stringify(afterOomIdle)}`,
    );
    await assertEc2EnginesGone();

    // 13B. Seed a multi-file >256 MiB MLX checkpoint directory from an isolated temporary directory,
    //      relocate its overflow shard(s) to the Gateway's `.data/s3-overflow/`, and delete the
    //      seeder directory so workers have NO local `.data/s3-overflow/` access for `manifest.overflowDir`
    //      and must stream overflow shard(s) over `GET /internal/s3-overflow/{bucket}/{shard_file}`!
    const mlxDirSrc = join(cliTmpDir, "mlx-sharded-checkpoint");
    await mkdir(mlxDirSrc, { recursive: true });
    await writeFile(
      join(mlxDirSrc, "config.json"),
      JSON.stringify({
        model_type: "qwen3",
        num_hidden_layers: 36,
        e2e_marker: "TAR_AND_REMOTE_OVERFLOW_OK",
      }),
      "utf8",
    );
    await writeFile(join(mlxDirSrc, "tokenizer.json"), JSON.stringify({ version: "1.0" }), "utf8");
    const dummyTensorBytes = Buffer.alloc(260 * 1024 * 1024, 0x42);
    dummyTensorBytes.write("TAIL_OVERFLOW_SHARD_MARKER_2026", 259 * 1024 * 1024, "utf8");
    await writeFile(join(mlxDirSrc, "model-00001-of-00001.safetensors"), dummyTensorBytes);

    const tempSeedCwd = join(cliTmpDir, "remote-seeder-cwd");
    await mkdir(join(tempSeedCwd, ".data"), { recursive: true });
    await symlink(resolve(".data/aws-emulator"), join(tempSeedCwd, ".data/aws-emulator"));

    const dirSeedProc = spawn({
      cmd: [
        resolve("./target/debug/neargpu-node-agent"),
        "seed-s3",
        mlxDirSrc,
        SHARDED_DIR_MODEL_S3_URI,
      ],
      cwd: tempSeedCwd,
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        AWS_REGION: "us-east-1",
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    const dirSeedExit = await dirSeedProc.exited;
    assert(dirSeedExit === 0, `directory seed-s3 exited with code ${dirSeedExit}`);

    const seededOverflowDir = join(tempSeedCwd, ".data/s3-overflow/inference-weights");
    const gatewayOverflowDir = resolve(".data/s3-overflow/inference-weights");
    await mkdir(gatewayOverflowDir, { recursive: true });
    const seededOverflowFiles = await readdir(seededOverflowDir);
    assert(
      seededOverflowFiles.some((f) => f.startsWith("e2e__qwen-gang-sharded-dir.part.")),
      `Expected overflow shard(s) in ${seededOverflowDir}, found ${JSON.stringify(seededOverflowFiles)}`,
    );
    for (const fileName of seededOverflowFiles) {
      await rename(join(seededOverflowDir, fileName), join(gatewayOverflowDir, fileName));
    }
    // Remove both `tempSeedCwd` (so `manifest.overflowDir` does not exist on disk!) and `mlxDirSrc`
    await rm(tempSeedCwd, { recursive: true, force: true });
    await rm(mlxDirSrc, { recursive: true, force: true });

    const authedOverflowProbe = await fetch(
      `${GATEWAY_PUBLIC_URL}/internal/s3-overflow/inference-weights/e2e__qwen-gang-sharded-dir.part.00016`,
      { headers: { "x-cluster-token": GATEWAY_CLUSTER_TOKEN } },
    );
    assert(
      authedOverflowProbe.status === 200,
      `Expected 200 on authenticated /internal/s3-overflow probe, got ${authedOverflowProbe.status}`,
    );
    await authedOverflowProbe.arrayBuffer();

    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-gang-sharded-dir",
      "--name",
      "Qwen3 Sharded MLX Directory + Remote Overflow",
      "--s3-uri",
      SHARDED_DIR_MODEL_S3_URI,
      "--engine",
      "mlx",
      "--vram-mb",
      "49152",
      "--skip-seed",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-gang-sharded-dir",
      "--model",
      "qwen-gang-sharded-dir",
      "--provider",
      "gang-tb-e2e",
      "--fallback-providers",
      "local-aws-emulator",
      "--max-replicas",
      "1",
      "--max-concurrent",
      "2",
      "--idle-timeout",
      String(IDLE_TIMEOUT_SEC),
    ]);

    // Write a 2-rank sharded MLX runner script verifying unpacked tar directory contents +
    // remote overflow tail marker + TCP collective barrier across Rank 0 and Rank 1
    const shardedRunnerPath = join(cliTmpDir, "e2e-mlx-sharded-runner.mjs");
    const shardedRunnerSource = `#!${process.execPath}
import { open, readFile } from "node:fs/promises";
import { join } from "node:path";
import { connect, createServer } from "node:net";

const argv = process.argv.slice(2);
const argVal = (flag) => {
  const idx = argv.indexOf(flag);
  return idx >= 0 && idx + 1 < argv.length ? argv[idx + 1] : undefined;
};
const modelDir = argVal("--model");
const alias = argVal("--alias") ?? "qwen-gang-sharded-dir";
const host = argVal("--host") ?? "127.0.0.1";
const port = Number(argVal("--port") ?? "0");
const headless = argv.includes("--headless-worker");

const cfg = JSON.parse(await readFile(join(modelDir, "config.json"), "utf8"));
if (cfg.e2e_marker !== "TAR_AND_REMOTE_OVERFLOW_OK") {
  throw new Error("Missing expected config.json marker in unpacked directory");
}
const fh = await open(join(modelDir, "model-00001-of-00001.safetensors"), "r");
const tailBuf = Buffer.alloc(64);
await fh.read(tailBuf, 0, 64, 259 * 1024 * 1024);
await fh.close();
if (!tailBuf.toString("utf8").includes("TAIL_OVERFLOW_SHARD_MARKER_2026")) {
  throw new Error("Missing remote overflow tail shard marker in unpacked safetensors");
}

const endpoints = JSON.parse(await readFile(process.env.MLX_HOSTFILE, "utf8"));
const [peer1Host, peer1PortStr] = String(endpoints[1]).split(":");
const peer1Port = Number(peer1PortStr);

if (headless || process.env.MLX_RANK !== "0") {
  const srv = createServer((sock) => {
    sock.write("RANK_1_SHARD_READY\\n");
    sock.end();
  });
  await new Promise((res) => srv.listen(peer1Port, peer1Host, res));
  await new Promise(() => {});
}

let rank1Handshake = "";
for (let attempt = 0; attempt < 150; attempt += 1) {
  try {
    rank1Handshake = await new Promise((resolveConn, rejectConn) => {
      const sock = connect({ host: peer1Host, port: peer1Port }, () => {});
      let buf = "";
      sock.on("data", (d) => { buf += d.toString("utf8"); });
      sock.on("end", () => resolveConn(buf.trim()));
      sock.on("error", rejectConn);
    });
    if (rank1Handshake === "RANK_1_SHARD_READY") break;
  } catch {
    await Bun.sleep(100);
  }
}
if (rank1Handshake !== "RANK_1_SHARD_READY") {
  throw new Error("Timed out waiting for Rank 1 sharded collective handshake");
}

Bun.serve({
  hostname: host,
  port,
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/health") {
      return Response.json({ status: "ok", worldSize: process.env.MLX_WORLD_SIZE });
    }
    if (u.pathname === "/v1/chat/completions" && req.method === "POST") {
      const body = await req.json();
      const text = "GANG_CLUSTER_READY SHARDED_TAR_OVERFLOW_VERIFIED GANG_REWAKE_OK";
      if (body.stream) {
        const chunk = JSON.stringify({
          id: "chatcmpl-sharded",
          object: "chat.completion.chunk",
          model: alias,
          choices: [{ index: 0, delta: { content: text }, finish_reason: null }],
        });
        const usage = JSON.stringify({
          id: "chatcmpl-sharded",
          object: "chat.completion.chunk",
          model: alias,
          choices: [],
          usage: { prompt_tokens: 18, completion_tokens: 8, total_tokens: 26 },
        });
        return new Response(\`data: \${chunk}\\n\\ndata: \${usage}\\n\\ndata: [DONE]\\n\\n\`, {
          headers: { "Content-Type": "text/event-stream" },
        });
      }
      return Response.json({
        id: "chatcmpl-sharded",
        object: "chat.completion",
        model: alias,
        choices: [{ index: 0, message: { role: "assistant", content: text }, finish_reason: "stop" }],
        usage: { prompt_tokens: 18, completion_tokens: 8, total_tokens: 26 },
      });
    }
    return new Response("Not Found", { status: 404 });
  },
});
`;
    await writeFile(shardedRunnerPath, shardedRunnerSource, "utf8");
    await chmod(shardedRunnerPath, 0o755);

    const gangCache0 = join(cliTmpDir, "gang-cache-0");
    const gangCache1 = join(cliTmpDir, "gang-cache-1");

    const gangMac0Proc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-gang-mac-0",
        "--vram-mb",
        "32768",
        "--peer-addr",
        "127.0.0.1",
        "--cache-dir",
        gangCache0,
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        MLX_DISTRIBUTED_BIN: shardedRunnerPath,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(gangMac0Proc);

    const gangMac1Proc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-gang-mac-1",
        "--vram-mb",
        "32768",
        "--peer-addr",
        "127.0.0.1",
        "--cache-dir",
        gangCache1,
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        MLX_DISTRIBUTED_BIN: shardedRunnerPath,
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(gangMac1Proc);

    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        standbyNodes: Array<{
          nodeId: string;
          peerAddr?: string;
          busy: boolean;
        }>;
      }>(["fleet"]);
      const ids = snap.standbyNodes.map((n) => n.nodeId);
      if (ids.includes("e2e-gang-mac-0") && ids.includes("e2e-gang-mac-1")) {
        break;
      }
      await Bun.sleep(200);
    }

    const gangIdleBefore = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{
        nodeId: string;
        vramMb: number;
        peerAddr?: string;
        rdmaCapable: boolean;
        busy: boolean;
      }>;
    }>(["fleet"]);
    assert(
      gangIdleBefore.standbyNodes.length === 2 &&
        gangIdleBefore.standbyNodes.every(
          (n) => n.vramMb === 32768 && n.peerAddr === "127.0.0.1" && !n.rdmaCapable && !n.busy,
        ),
      `Expected 2 idle 32 GiB standby gang nodes on 127.0.0.1, got ${JSON.stringify(gangIdleBefore)}`,
    );

    // 1. Wake 48 GiB `qwen-gang-sharded-dir` across Rank 0 (`e2e-gang-mac-0`) and Rank 1 (`e2e-gang-mac-1`)
    const gangStreamRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-gang-sharded-dir",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word GANG_CLUSTER_READY and nothing else.",
          },
        ],
      }),
    });
    assert(gangStreamRes.ok, `Two-node gang streaming completion failed: ${gangStreamRes.status}`);
    const gangStreamText = collectSseTextContent(await gangStreamRes.text());
    console.log(`    Two-node MLX gang Rank 0 streamed response: "${gangStreamText.trim()}"`);
    assert(
      gangStreamText.toUpperCase().includes("GANG_CLUSTER_READY") &&
        gangStreamText.toUpperCase().includes("SHARDED_TAR_OVERFLOW_VERIFIED"),
      `Expected GANG_CLUSTER_READY + SHARDED_TAR_OVERFLOW_VERIFIED from Rank 0 sharded gang worker, got "${gangStreamText}"`,
    );

    const gangActiveSnap = await execNgpuJson<{
      workers: Array<{
        workerId: string;
        providerId: string;
        inferenceBaseUrl: string;
      }>;
      standbyNodes: Array<{
        nodeId: string;
        busy: boolean;
        activeWorkerId: string | null;
      }>;
    }>(["fleet"]);
    assert(
      gangActiveSnap.workers.length === 1 &&
        gangActiveSnap.workers[0]!.providerId === "gang-tb-e2e" &&
        gangActiveSnap.workers[0]!.workerId.startsWith("wrk-gang-") &&
        gangActiveSnap.workers[0]!.inferenceBaseUrl.startsWith("tunnel://wrk-gang-"),
      `Expected 1 logical wrk-gang-* worker on gang-tb-e2e, got ${JSON.stringify(gangActiveSnap)}`,
    );
    const activeGangWorkerId = gangActiveSnap.workers[0]!.workerId;
    assert(
      gangActiveSnap.standbyNodes.length === 2 &&
        gangActiveSnap.standbyNodes.every((n) => n.busy && n.activeWorkerId === activeGangWorkerId),
      `Expected both Rank 0 and Rank 1 standby nodes busy under ${activeGangWorkerId}, got ${JSON.stringify(gangActiveSnap.standbyNodes)}`,
    );

    // Verify materialized MLX distributed ring hostfiles AND unpacked tar directories for Rank 0 and Rank 1
    const safeGangId = activeGangWorkerId.replace(/[^A-Za-z0-9_-]/g, "_");
    const rank0Hostfile = join(gangCache0, "gang", `${safeGangId}-mlx-rank-0.json`);
    const rank1Hostfile = join(gangCache1, "gang", `${safeGangId}-mlx-rank-1.json`);
    assert(
      (await Bun.file(rank0Hostfile).exists()) && (await Bun.file(rank1Hostfile).exists()),
      `Expected MLX distributed ring hostfiles at ${rank0Hostfile} and ${rank1Hostfile}`,
    );
    assert(
      (await Bun.file(
        join(gangCache0, "inference-weights", "e2e__qwen-gang-sharded-dir.dir", "config.json"),
      ).exists()) &&
        (await Bun.file(
          join(gangCache1, "inference-weights", "e2e__qwen-gang-sharded-dir.dir", "config.json"),
        ).exists()),
      "Expected unpacked MLX directory checkpoints in both isolated gang node caches",
    );
    const rank0Endpoints = (await Bun.file(rank0Hostfile).json()) as string[];
    assert(
      Array.isArray(rank0Endpoints) &&
        rank0Endpoints.length === 2 &&
        rank0Endpoints[0]!.startsWith("127.0.0.1:") &&
        rank0Endpoints[1]!.startsWith("127.0.0.1:") &&
        rank0Endpoints[0] !== rank0Endpoints[1],
      `Expected 2 distinct 127.0.0.1:<port> ring endpoints in MLX hostfile, got ${JSON.stringify(rank0Endpoints)}`,
    );

    // 2. Wait for atomic two-rank idle StopEngine unload
    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 3}s for atomic two-rank gang StopEngine idle unload...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 3) * 1000);

    const gangAfterIdleSnap = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{
        nodeId: string;
        busy: boolean;
        activeWorkerId: string | null;
      }>;
    }>(["fleet"]);
    assert(
      gangAfterIdleSnap.workers.length === 0 &&
        gangAfterIdleSnap.standbyNodes.length === 2 &&
        gangAfterIdleSnap.standbyNodes.every((n) => !n.busy && n.activeWorkerId === null),
      `Expected both gang ranks unloaded (workers=0, busy=false), got ${JSON.stringify(gangAfterIdleSnap)}`,
    );

    // 3. Re-wake gang via explicit `qwen-gang-sharded-dir@gang-tb-e2e` (exercising warm `.ngpu_manifest_bytes` directory cache hit),
    //    then kill follower Rank 1 -> verify surviving Rank 0 is immediately fenced back to idle!
    const gangRewakeRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-gang-sharded-dir@gang-tb-e2e",
        stream: false,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word GANG_REWAKE_OK.",
          },
        ],
      }),
    });
    assert(
      gangRewakeRes.ok,
      `Explicit qwen-gang-sharded-dir@gang-tb-e2e re-wake failed: ${gangRewakeRes.status}`,
    );

    console.log(
      "    Disconnecting follower Rank 1 (`e2e-gang-mac-1`) mid-session to verify immediate Rank 0 fencing & partial-gang cloud failover...",
    );
    gangMac1Proc.kill("SIGTERM");
    await gangMac1Proc.exited;

    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        workers: unknown[];
        standbyNodes: Array<{ nodeId: string; busy: boolean }>;
      }>(["fleet"]);
      if (
        snap.standbyNodes.length === 1 &&
        !snap.standbyNodes[0]!.busy &&
        snap.workers.length === 0
      ) {
        break;
      }
      await Bun.sleep(150);
    }
    const fencedSnap = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      fencedSnap.workers.length === 0 &&
        fencedSnap.standbyNodes.length === 1 &&
        fencedSnap.standbyNodes[0]!.nodeId === "e2e-gang-mac-0" &&
        !fencedSnap.standbyNodes[0]!.busy,
      `Expected surviving Rank 0 fenced to idle after Rank 1 disconnect, got ${JSON.stringify(fencedSnap)}`,
    );

    // 4. With Rank 1 offline and Rank 0 connected (32 GiB < 48 GiB), bare `qwen-gang-mlx`
    //    must leave Rank 0 idle and fail over automatically to `local-aws-emulator`!
    const gangFailoverRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-gang-mlx",
        stream: true,
        temperature: 0,
        messages: [
          {
            role: "user",
            content: "Reply with the exact word GANG_FAILOVER_OK and nothing else.",
          },
        ],
      }),
    });
    assert(
      gangFailoverRes.ok,
      `Partial-gang failover completion failed: ${gangFailoverRes.status}`,
    );
    const gangFailoverText = collectSseTextContent(await gangFailoverRes.text());
    console.log(`    Partial-gang EC2 failover streamed response: "${gangFailoverText.trim()}"`);
    assert(
      gangFailoverText.toUpperCase().includes("GANG_FAILOVER_OK"),
      `Expected GANG_FAILOVER_OK after partial-gang cloud failover, got "${gangFailoverText}"`,
    );

    const gangFailoverFleet = await execNgpuJson<{
      workers: Array<{
        workerId: string;
        providerId: string;
        inferenceBaseUrl: string;
      }>;
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      gangFailoverFleet.workers.length === 1 &&
        gangFailoverFleet.workers[0]!.providerId === "local-aws-emulator" &&
        gangFailoverFleet.standbyNodes.length === 1 &&
        !gangFailoverFleet.standbyNodes[0]!.busy,
      `Expected fallback worker on local-aws-emulator while surviving Rank 0 remains busy=false, got ${JSON.stringify(gangFailoverFleet)}`,
    );

    gangMac0Proc.kill("SIGTERM");
    await gangMac0Proc.exited;
    await rm(gangCache0, { recursive: true, force: true });
    await rm(gangCache1, { recursive: true, force: true });
    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 4}s for gang cloud-failover EC2 worker to scale back to zero...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);

    const afterGangFailoverIdle = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: unknown[];
    }>(["fleet"]);
    assert(
      afterGangFailoverIdle.workers.length === 0 && afterGangFailoverIdle.standbyNodes.length === 0,
      `Expected 0 workers and 0 standby nodes after gang failover cleanup, got ${JSON.stringify(afterGangFailoverIdle)}`,
    );
    await assertEc2EnginesGone();

    console.log(
      "==> [14/15] Verifying opt-in `--engine splash` standby supervision (`0700` persistent cache, `/v1/chat/completions` & `/v1/messages` streaming, tool-schema key order, mid-stream `CancelHttpRequest` disconnect abort, and `SPLASH_SOFT_RELEASE=1` + graceful `SIGTERM` cache flush)...",
    );
    await execNgpuJson([
      "providers",
      "add",
      "--id",
      "splash-mac-e2e",
      "--name",
      "E2E Single-Mac Splash Standby",
      "--kind",
      "remote-node",
      "--endpoint-url",
      "node://e2e-splash-mac",
    ]);
    await execNgpuJson([
      "models",
      "push",
      "--id",
      "qwen-splash-e2e",
      "--name",
      "Qwen4 Splash Supervised Standby",
      "--engine",
      "splash",
      "--s3-uri",
      SHARDED_DIR_MODEL_S3_URI,
      "--vram-mb",
      "16384",
      "--context-length",
      "65536",
      "--extra-arg",
      "--max-concurrent-requests",
      "--extra-arg",
      "2",
      "--skip-seed",
    ]);
    await execNgpuJson([
      "deployments",
      "create",
      "--id",
      "dep-qwen-splash-e2e",
      "--model",
      "qwen-splash-e2e",
      "--provider",
      "splash-mac-e2e",
      "--max-replicas",
      "1",
      "--max-concurrent",
      "2",
      "--idle-timeout",
      String(IDLE_TIMEOUT_SEC),
    ]);

    const splashStubPath = join(cliTmpDir, "e2e-splash-stub.mjs");
    const splashStubSource = `#!${process.execPath}
import { readFile, stat, writeFile } from "node:fs/promises";
import { join } from "node:path";

const argv = process.argv.slice(2);
if (argv[0] !== "serve") {
  throw new Error(\`Expected first argument "serve", got \${JSON.stringify(argv)}\`);
}
const argVal = (flag) => {
  const idx = argv.indexOf(flag);
  return idx >= 0 && idx + 1 < argv.length ? argv[idx + 1] : undefined;
};
const modelPath = argVal("--model-dir");
const servedName = argVal("--served-model-name");
const host = argVal("--host") ?? "127.0.0.1";
const port = Number(argVal("--port") ?? "0");
const maxContext = argVal("--max-context");
const decodeGap = argVal("--decode-gap");
const strictThinking = argVal("--strict-thinking");
const maxRequests = argVal("--max-concurrent-requests");
const cacheDir = argVal("--cache-dir");

// Splash refuses flags it does not know, and anything but an OWNER/REPO name as --model
const knownFlags = [
  "--model",
  "--model-dir",
  "--draft-model",
  "--served-model-name",
  "--announce-served-name",
  "--host",
  "--port",
  "--max-context",
  "--max-concurrent-requests",
  "--persistent-cache",
  "--cache-dir",
  "--decode-gap",
  "--strict-thinking",
];
const unknownFlags = argv.filter((a) => a.startsWith("--") && !knownFlags.includes(a));
if (unknownFlags.length > 0) {
  throw new Error(\`splash serve: error: unrecognized arguments: \${unknownFlags.join(" ")}\`);
}
if (!/^\\w([\\w.-]*\\w)?\\/\\w([\\w.-]{0,94}\\w)?$/.test(argVal("--model") ?? "")) {
  throw new Error("splash serve: error: model must be a full repository ID (owner/repo)");
}

if (
  servedName !== "qwen-splash-e2e" ||
  !argv.includes("--announce-served-name") ||
  maxContext !== "65536" ||
  !argv.includes("--persistent-cache") ||
  !cacheDir ||
  decodeGap !== "5000" ||
  strictThinking !== "auto" ||
  maxRequests !== "2"
) {
  throw new Error(\`Unexpected splash serve CLI args: \${JSON.stringify(argv)}\`);
}

const cacheMode = (await stat(cacheDir)).mode & 0o777;
if (cacheMode !== 0o700) {
  throw new Error(\`Expected 0700 on --cache-dir, got \${cacheMode.toString(8)}\`);
}
const modelCfg = JSON.parse(await readFile(join(modelPath, "config.json"), "utf8"));
await writeFile(
  join(cacheDir, "boot_verified.json"),
  JSON.stringify({ argv, cacheModeOctal: cacheMode.toString(8), marker: modelCfg.e2e_marker }),
  "utf8",
);

const server = Bun.serve({
  hostname: host,
  port,
  async fetch(req) {
    const u = new URL(req.url);
    if (u.pathname === "/health") {
      return Response.json({ status: "ok", engine: "splash" });
    }
    if (u.pathname === "/v1/memory/release" && req.method === "POST") {
      await writeFile(join(cacheDir, "memory_release.marker"), "released\\n", "utf8");
      return Response.json({ status: "released" });
    }
    if (u.pathname === "/v1/chat/completions" && req.method === "POST") {
      const rawText = await req.text();
      const body = JSON.parse(rawText);
      const userPrompt = String(body.messages?.[0]?.content ?? "");
      if (userPrompt.includes("HOLD_STREAM_FOR_CANCEL")) {
        let timer = null;
        const markAborted = async () => {
          if (timer) clearInterval(timer);
          timer = null;
          await writeFile(join(cacheDir, "stream_aborted.marker"), "aborted\\n", "utf8");
        };
        req.signal.addEventListener("abort", () => {
          void markAborted();
        });
        const enc = new TextEncoder();
        const stream = new ReadableStream({
          start(controller) {
            const first = JSON.stringify({
              id: "chatcmpl-splash-cancel",
              object: "chat.completion.chunk",
              model: servedName,
              choices: [{ index: 0, delta: { content: "SPLASH_CANCEL_CHUNK_1 " }, finish_reason: null }],
            });
            controller.enqueue(enc.encode(\`data: \${first}\\n\\n\`));
            timer = setInterval(() => {
              try {
                controller.enqueue(enc.encode(": splash-generating\\n\\n"));
              } catch {
                void markAborted();
              }
            }, 60);
          },
          async cancel() {
            await markAborted();
          },
        });
        return new Response(stream, {
          headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
        });
      }

      const zIdx = rawText.indexOf('"zebra":');
      const bIdx = rawText.indexOf('"beta":');
      const aIdx = rawText.indexOf('"alpha":');
      const orderTag =
        zIdx >= 0 && zIdx < bIdx && bIdx < aIdx ? "KEY_ORDER_ZEBRA_BETA_ALPHA" : "KEY_ORDER_BROKEN";
      const text = \`SPLASH_OPENAI_STREAM_OK \${orderTag}\`;
      if (body.stream === false) {
        return new Response(
          JSON.stringify({
            id: "chatcmpl-splash-sync",
            object: "chat.completion",
            model: servedName,
            choices: [{ index: 0, message: { role: "assistant", content: "SPLASH_SYNC_OK" }, finish_reason: "stop" }],
            usage: {
              prompt_tokens: 36,
              completion_tokens: 8,
              total_tokens: 44,
              prompt_tokens_details: { cached_tokens: 18 },
            },
            timings: {
              prompt_per_second: 1980.0,
              predicted_per_second: 81.5,
            },
          }),
          {
            headers: {
              "Content-Type": "application/json",
              Server: "splash-e2e/0.4.2",
            },
          },
        );
      }
      const chunk = JSON.stringify({
        id: "chatcmpl-splash",
        object: "chat.completion.chunk",
        model: servedName,
        choices: [{ index: 0, delta: { content: text }, finish_reason: null }],
      });
      const usage = JSON.stringify({
        id: "chatcmpl-splash",
        object: "chat.completion.chunk",
        model: servedName,
        choices: [],
        usage: {
          prompt_tokens: 42,
          completion_tokens: 9,
          total_tokens: 51,
          prompt_tokens_details: { cached_tokens: 24 },
        },
        timings: {
          prompt_per_second: 2240.5,
          predicted_per_second: 84.2,
        },
      });
      return new Response(\`data: \${chunk}\\n\\ndata: \${usage}\\n\\ndata: [DONE]\\n\\n\`, {
        headers: {
          "Content-Type": "text/event-stream",
          Server: "splash-e2e/0.4.2",
        },
      });
    }
    if (u.pathname === "/v1/messages" && req.method === "POST") {
      const sse = [
        'event: message_start',
        'data: {"type":"message_start","message":{"id":"msg_splash_1","type":"message","role":"assistant","model":"qwen-splash-e2e","usage":{"input_tokens":55,"cache_read_input_tokens":30,"output_tokens":1}}}',
        '',
        'event: content_block_start',
        'data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}',
        '',
        'event: content_block_delta',
        'data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"SPLASH_ANTHROPIC_STREAM_OK"}}',
        '',
        'event: message_delta',
        'data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":11}}',
        '',
        'event: message_stop',
        'data: {"type":"message_stop"}',
        '',
        '',
      ].join("\\n");
      return new Response(sse, {
        headers: {
          "Content-Type": "text/event-stream",
          Server: "splash-e2e/0.4.2",
        },
      });
    }
    return new Response("Not Found", { status: 404 });
  },
});

process.on("SIGTERM", async () => {
  await writeFile(join(cacheDir, "sigterm_cache_flush.marker"), "flushed\\n", "utf8");
  server.stop(true);
  process.exit(0);
});
`;
    await writeFile(splashStubPath, splashStubSource, "utf8");
    await chmod(splashStubPath, 0o755);

    const splashWorkerCacheDir = join(cliTmpDir, "splash-worker-cache");
    const splashStandbyProc = spawn({
      cmd: [
        "bun",
        "packages/cli/src/cli.ts",
        "--config",
        cliConfigPath,
        "node",
        "join",
        "--node-id",
        "e2e-splash-mac",
        "--vram-mb",
        "32768",
        "--cache-dir",
        splashWorkerCacheDir,
        "--once",
      ],
      env: {
        ...process.env,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        SPLASH_BIN: splashStubPath,
        SPLASH_SOFT_RELEASE: "1",
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(splashStandbyProc);

    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        standbyNodes: Array<{ nodeId: string }>;
      }>(["fleet"]);
      if (snap.standbyNodes.some((n) => n.nodeId === "e2e-splash-mac")) {
        break;
      }
      await Bun.sleep(200);
    }

    // 14A. OpenAI `/v1/chat/completions` streaming + nested tool-schema JSON key order preservation
    const splashOpenAiBody =
      '{"model":"qwen-splash-e2e@splash-mac-e2e","stream":true,"tools":[{"type":"function","function":{"name":"edit_file","parameters":{"type":"object","properties":{"zebra":{"type":"string"},"beta":{"type":"number"},"alpha":{"type":"boolean"}}}}}],"messages":[{"role":"user","content":"Verify Splash OpenAI SSE and key ordering"}]}';
    const splashOpenAiRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: splashOpenAiBody,
    });
    assert(splashOpenAiRes.ok, `Splash /v1/chat/completions failed: ${splashOpenAiRes.status}`);
    const splashOpenAiText = collectSseTextContent(await splashOpenAiRes.text());
    console.log(`    Splash OpenAI streamed response: "${splashOpenAiText.trim()}"`);
    assert(
      splashOpenAiText.includes("SPLASH_OPENAI_STREAM_OK") &&
        splashOpenAiText.includes("KEY_ORDER_ZEBRA_BETA_ALPHA"),
      `Expected SPLASH_OPENAI_STREAM_OK + KEY_ORDER_ZEBRA_BETA_ALPHA, got "${splashOpenAiText}"`,
    );

    const splashCacheDir = join(splashWorkerCacheDir, "splash-cache");
    const splashCacheStat = await stat(splashCacheDir);
    assert(
      (splashCacheStat.mode & 0o777) === 0o700,
      `Expected 0700 on ${splashCacheDir}, got ${(splashCacheStat.mode & 0o777).toString(8)}`,
    );
    assert(
      await Bun.file(join(splashCacheDir, "boot_verified.json")).exists(),
      "Expected boot_verified.json written by SPLASH_BIN stub",
    );

    // 14B. Anthropic `/v1/messages` streaming through the same warm Splash worker
    const splashAnthRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/messages`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        "x-api-key": apiKey,
        "anthropic-version": "2023-06-01",
      },
      body: JSON.stringify({
        model: "qwen-splash-e2e",
        max_tokens: 128,
        stream: true,
        system: "You are a concise Apple Silicon systems engineer.",
        messages: [{ role: "user", content: "Verify Anthropic SSE on Splash" }],
      }),
    });
    assert(splashAnthRes.ok, `Splash /v1/messages failed: ${splashAnthRes.status}`);
    const splashAnthSse = await splashAnthRes.text();
    assert(
      splashAnthSse.includes("SPLASH_ANTHROPIC_STREAM_OK"),
      `Expected SPLASH_ANTHROPIC_STREAM_OK in Anthropic SSE stream, got "${splashAnthSse}"`,
    );

    // 14B-2. Non-streaming Splash request (`ttftMs === 0`) + multi-stream `session-replay` (`--streams 1,2`)
    const splashSyncRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-splash-e2e",
        stream: false,
        messages: [{ role: "user", content: "Verify Splash non-streaming telemetry" }],
      }),
    });
    assert(splashSyncRes.ok, `Splash non-streaming completion failed: ${splashSyncRes.status}`);

    const splashReplayOut = await runBenchmark({
      suite: "session-replay",
      harness: "agent-loop",
      modelId: "qwen-splash-e2e",
      streams: [1, 2],
      gatewayUrl: GATEWAY_PUBLIC_URL,
      controlPlaneUrl: CONTROL_PLANE_URL,
      outputDir: join(cliTmpDir, "splash-session-replay"),
      usageFlushDelayMs: 120,
    });
    assert(
      splashReplayOut.scorecard.passRatePct === 100 &&
        splashReplayOut.scorecard.engine === "splash" &&
        splashReplayOut.scorecard.engineVersion === "splash-e2e/0.4.2" &&
        splashReplayOut.scorecard.engineConfig?.contextLength === 65536 &&
        (splashReplayOut.scorecard.telemetry.cachedTokens ?? 0) > 0 &&
        (splashReplayOut.scorecard.telemetry.avgPromptTokPerSec ?? 0) > 0 &&
        (splashReplayOut.scorecard.telemetry.avgGenerationTokPerSec ?? 0) > 0 &&
        splashReplayOut.scorecard.sessionReplay?.tiers.length === 2,
      `Expected 100% session-replay scorecard with splash engine/cache/tok-s telemetry, got ${JSON.stringify(splashReplayOut.scorecard)}`,
    );

    // 14C. Mid-stream client disconnect (`AbortController.abort()`) -> `CancelHttpRequest` aborts Splash stream immediately!
    const cancelAc = new AbortController();
    const cancelStreamRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${apiKey}`,
      },
      body: JSON.stringify({
        model: "qwen-splash-e2e",
        stream: true,
        messages: [{ role: "user", content: "HOLD_STREAM_FOR_CANCEL" }],
      }),
      signal: cancelAc.signal,
    });
    assert(cancelStreamRes.ok && cancelStreamRes.body !== null, "Expected cancel stream 200 OK");
    const cancelReader = cancelStreamRes.body.getReader();
    const textDecoder = new TextDecoder();
    let cancelAccum = "";
    while (true) {
      const { value, done } = await cancelReader.read();
      if (done) break;
      cancelAccum += textDecoder.decode(value, { stream: true });
      if (cancelAccum.includes("SPLASH_CANCEL_CHUNK_1")) {
        break;
      }
    }
    assert(
      cancelAccum.includes("SPLASH_CANCEL_CHUNK_1"),
      `Expected initial chunk before abort, got "${cancelAccum}"`,
    );
    cancelAc.abort();

    const streamAbortedMarker = join(splashCacheDir, "stream_aborted.marker");
    for (let i = 0; i < 40; i += 1) {
      const snap = await execNgpuJson<{
        workers: Array<{ modelId: string; inFlight: number }>;
      }>(["fleet"]);
      const splashWrk = snap.workers.find((w) => w.modelId === "qwen-splash-e2e");
      if ((await Bun.file(streamAbortedMarker).exists()) && splashWrk?.inFlight === 0) {
        break;
      }
      await Bun.sleep(100);
    }
    assert(
      await Bun.file(streamAbortedMarker).exists(),
      "Expected CancelHttpRequest to abort local Splash HTTP stream immediately upon client disconnect",
    );
    const afterCancelSnap = await execNgpuJson<{
      workers: Array<{ modelId: string; inFlight: number }>;
    }>(["fleet"]);
    assert(
      afterCancelSnap.workers.find((w) => w.modelId === "qwen-splash-e2e")?.inFlight === 0,
      `Expected inFlight=0 on Splash worker after client disconnect, got ${JSON.stringify(afterCancelSnap)}`,
    );

    // 14D. Wait for idle StopEngine -> verify `POST /v1/memory/release` (`SPLASH_SOFT_RELEASE=1`) + graceful `SIGTERM` cache flush!
    console.log(
      `    Waiting ${IDLE_TIMEOUT_SEC + 3}s for Splash idle StopEngine soft-release & graceful SIGTERM cache flush...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 3) * 1000);
    const afterSplashIdle = await execNgpuJson<{
      workers: unknown[];
      standbyNodes: Array<{ nodeId: string; busy: boolean }>;
    }>(["fleet"]);
    assert(
      afterSplashIdle.workers.length === 0 &&
        afterSplashIdle.standbyNodes.some((n) => n.nodeId === "e2e-splash-mac" && !n.busy),
      `Expected Splash worker unloaded and e2e-splash-mac idle, got ${JSON.stringify(afterSplashIdle)}`,
    );
    assert(
      await Bun.file(join(splashCacheDir, "memory_release.marker")).exists(),
      "Expected SPLASH_SOFT_RELEASE=1 to invoke POST /v1/memory/release before stopping Splash",
    );
    assert(
      await Bun.file(join(splashCacheDir, "sigterm_cache_flush.marker")).exists(),
      "Expected graceful SIGTERM handler to flush Splash persistent cache before exit",
    );

    const splashUsage = await execNgpuJson<{
      events: number;
      promptTokens: number;
      completionTokens: number;
      cachedTokens: number;
      avgPromptTokPerSec: number | null;
      avgGenerationTokPerSec: number | null;
      engines: string[];
      usage: Array<{
        engine: string | null;
        engineVersion: string | null;
        providerId: string | null;
        cachedTokens: number;
        ttftMs: number;
      }>;
    }>([
      "usage",
      "--model",
      "qwen-splash-e2e",
      "--engine",
      "splash",
      "--provider",
      "splash-mac-e2e",
    ]);
    assert(
      splashUsage.events >= 12 &&
        splashUsage.promptTokens >= 133 &&
        splashUsage.completionTokens >= 28 &&
        splashUsage.cachedTokens > 0 &&
        (splashUsage.avgPromptTokPerSec ?? 0) > 0 &&
        (splashUsage.avgGenerationTokPerSec ?? 0) > 0 &&
        splashUsage.engines.includes("splash") &&
        splashUsage.usage.some(
          (u) =>
            u.ttftMs === 0 &&
            u.engine === "splash" &&
            u.engineVersion === "splash-e2e/0.4.2" &&
            u.providerId === "splash-mac-e2e" &&
            u.cachedTokens === 18,
        ),
      `Expected enriched OpenAI + Anthropic + session-replay telemetry events for qwen-splash-e2e, got ${JSON.stringify(splashUsage)}`,
    );

    splashStandbyProc.kill("SIGTERM");
    await splashStandbyProc.exited;
    await rm(splashWorkerCacheDir, { recursive: true, force: true });

    console.log(
      "==> [15/15] Executing offline `ngpu adapt quantize` (`llama-imatrix` + `llama-quantize`) into `aws/aws-emulator` S3 & `ngpu adapt gate` promotion...",
    );
    const calibrationCorpusPath = join(cliTmpDir, "repo-calibration.txt");
    const calibrationText = [
      await Bun.file("README.md").text(),
      await Bun.file("crates/protocol/src/lib.rs").text(),
    ].join("\n\n");
    await Bun.write(calibrationCorpusPath, calibrationText);

    const quantJobOut = await execNgpuJson<{
      id: string;
      job: { id: string; status: string; outputS3Uri: string };
      registeredModelId?: string;
    }>([
      "adapt",
      "quantize",
      "--id",
      "e2e-imatrix-job",
      "--base-model",
      "qwen-coder",
      "--dataset",
      calibrationCorpusPath,
      "--dataset-s3-uri",
      "s3://inference-weights/corpora/e2e-repo-calibration.txt",
      "--output-s3-uri",
      ADAPTED_MODEL_S3_URI,
      "--target-quant",
      "Q4_0",
      "--chunks",
      "1",
      "--allow-requantize",
      "--s3-endpoint-url",
      AWS_EMULATOR_URL,
      "--s3-region",
      "us-east-1",
      "--register-model",
      "qwen-coder-imatrix",
    ]);
    assert(
      quantJobOut.id === "e2e-imatrix-job" &&
        quantJobOut.job.status === "completed" &&
        quantJobOut.registeredModelId === "qwen-coder-imatrix",
      `Expected completed adaptation job & registered model, got ${JSON.stringify(quantJobOut)}`,
    );

    const catalogAfterAdapt = await execNgpuJson<{
      models: Array<{ id: string; s3Uri: string }>;
    }>(["models", "list"]);
    assert(
      catalogAfterAdapt.models.some(
        (m) => m.id === "qwen-coder-imatrix" && m.s3Uri === ADAPTED_MODEL_S3_URI,
      ),
      "Expected qwen-coder-imatrix in Control Plane model catalog",
    );

    const gateOut = await execNgpuJson<{
      passed: boolean;
      status: string;
      comparison: {
        baselinePassRatePct: number;
        candidatePassRatePct: number;
        passRateDeltaPct: number;
        ttftDeltaMs: number;
      };
    }>([
      "adapt",
      "gate",
      "--job-id",
      "e2e-imatrix-job",
      "--baseline",
      baselineScorecardPath,
      "--candidate",
      candidateScorecardPath,
      "--max-regression-pct",
      "0",
    ]);
    console.log(
      `    Promotion Gate Result: status=${gateOut.status} passed=${gateOut.passed} (${gateOut.comparison.baselinePassRatePct}% -> ${gateOut.comparison.candidatePassRatePct}%, ttftDelta=${gateOut.comparison.ttftDeltaMs}ms)`,
    );
    assert(
      gateOut.passed && gateOut.status === "promoted",
      `Expected promotion gate to pass and promote e2e-imatrix-job, got ${JSON.stringify(gateOut)}`,
    );

    const promotedJobs = await execNgpuJson<{
      jobs: Array<{ id: string; status: string; candidateScorePct: number }>;
    }>(["adapt", "jobs", "--status", "promoted"]);
    assert(
      promotedJobs.jobs.some((j) => j.id === "e2e-imatrix-job" && j.status === "promoted"),
      `Expected e2e-imatrix-job in promoted jobs list, got ${JSON.stringify(promotedJobs)}`,
    );

    const usageData = (await (
      await fetch(`${CONTROL_PLANE_URL}/api/v1/usage?limit=200`)
    ).json()) as { usage: unknown[] };

    console.log(
      `\n✅ ALL 15 OFFLINE END-TO-END, STANDBY TUNNEL, THUNDERBOLT GANG CLUSTERING, SPLASH SUPERVISION, STREAM CANCELLATION, EXPLICIT PROVIDER TARGETING, FAILOVER, SPECULATIVE & ADAPTATION STAGES PASSED! (${usageData.usage.length} total usage events recorded, all workers & persisted leases scaled cleanly back to 0)`,
    );
  } finally {
    await cleanup();
  }
}

await main();
