import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { spawn, type Subprocess } from "bun";
import { runBenchmark } from "../packages/bench/src/index.ts";

const MODEL_LOCAL_PATH =
  ".data/models/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
const MODEL_S3_URI =
  "s3://inference-weights/Qwen3-4B-Instruct-2507-Q4_K_M.gguf";
const AWS_EMULATOR_URL =
  process.env.AWS_ENDPOINT_URL ?? "https://127.0.0.1:9297";
const CONTROL_PLANE_URL = "http://127.0.0.1:3001";
const GATEWAY_PUBLIC_URL = "http://127.0.0.1:8080";
const GATEWAY_CLUSTER_TOKEN = "e2e-cluster-token-secret-2026";
const IDLE_TIMEOUT_SEC = 12;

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

async function main() {
  const children: Subprocess[] = [];
  const cleanup = async () => {
    for (const proc of children.reverse()) {
      try {
        proc.kill("SIGTERM");
      } catch {
        // ignore
      }
    }
    await Bun.sleep(500);
  };

  process.on("SIGINT", async () => {
    await cleanup();
    process.exit(1);
  });

  try {
    console.log("==> [1/9] Seeding Qwen3-4B GGUF into aws/aws-emulator S3...");
    const seedProc = spawn({
      cmd: [
        "./target/debug/neargpu-node-agent",
        "seed-s3",
        MODEL_LOCAL_PATH,
        MODEL_S3_URI,
      ],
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

    console.log("==> [2/9] Starting Portable Control Plane (Bun + Hono + Better Auth + Drizzle/PGlite)...");
    const cpProc = spawn({
      cmd: ["bun", "apps/control-plane/src/server.ts"],
      env: {
        ...process.env,
        CONTROL_PLANE_PORT: "3001",
        DATABASE_URL: `memory://`,
        AWS_ENDPOINT_URL: AWS_EMULATOR_URL,
        DEFAULT_MODEL_S3_URI: MODEL_S3_URI,
        DEFAULT_IDLE_TIMEOUT_SEC: String(IDLE_TIMEOUT_SEC),
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(cpProc);
    await waitForHttpOk(`${CONTROL_PLANE_URL}/health`);

    console.log("==> [3/9] Starting Rust Gateway (:8080/:8081) & Local EC2 Reconciler...");
    const gwProc = spawn({
      cmd: ["./target/debug/neargpu-gateway"],
      env: {
        ...process.env,
        CONTROL_PLANE_URL,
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
      },
      stdout: "inherit",
      stderr: "inherit",
    });
    children.push(recProc);

    console.log("==> [4/9] Issuing Better Auth session & scoped `ngpu_sk_...` harness API key...");
    const unauthRes = await fetch(`${GATEWAY_PUBLIC_URL}/v1/models`);
    assert(unauthRes.status === 401, `Expected 401 without key, got ${unauthRes.status}`);

    const signUpRes = await fetch(`${CONTROL_PLANE_URL}/api/auth/sign-up/email`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        name: "E2E Harness User",
        email: `e2e-${Date.now()}@local.inference`,
        password: "e2e-test-password-123456!",
      }),
    });
    assert(signUpRes.ok, `Better Auth sign-up failed: ${signUpRes.status}`);
    const signUpJson = (await signUpRes.json()) as { token: string };
    const bearer = signUpRes.headers.get("set-auth-token") ?? signUpJson.token;

    const keyRes = await fetch(`${CONTROL_PLANE_URL}/api/v1/keys`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${bearer}`,
      },
      body: JSON.stringify({
        name: "e2e-opencode-key",
        allowedModels: ["qwen-coder"],
      }),
    });
    assert(keyRes.status === 201, `Key creation failed: ${keyRes.status}`);
    const { id: apiKeyId, rawKey: apiKey } = (await keyRes.json()) as {
      id: string;
      rawKey: string;
    };
    console.log(`    Issued key: ${apiKey.slice(0, 14)}... (id=${apiKeyId})`);

    const unauthFleetRes = await fetch(`${GATEWAY_PUBLIC_URL}/internal/fleet`);
    assert(
      unauthFleetRes.status === 401,
      `Expected 401 on /internal/fleet without x-cluster-token, got ${unauthFleetRes.status}`,
    );

    const fleetBefore = (await (
      await fetch(`${GATEWAY_PUBLIC_URL}/internal/fleet`, {
        headers: { "x-cluster-token": GATEWAY_CLUSTER_TOKEN },
      })
    ).json()) as { workers: unknown[] };
    assert(
      fleetBefore.workers.length === 0,
      `Expected 0 warm workers initially, found ${fleetBefore.workers.length}`,
    );
    console.log("    Verified initial scale = 0 (zero active GPU workers).");

    console.log("==> [5/9] Sending Cold-Start Streaming Tool-Call Request (Scale 0 -> 1 via aws-emulator EC2 + S3)...");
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
      assembledToolName === "read_file" &&
      assembledToolArgs.includes("Cargo.toml");
    console.log(
      `    Cold-start stream completed in ${coldTotalMs}ms (keepalive=${sawKeepalive}, tool=${assembledToolName}(${assembledToolArgs}))`,
    );
    assert(sawKeepalive, "Expected SSE `: keepalive` comment during cold start");
    assert(
      sawToolCall,
      `Expected structured tool call read_file(Cargo.toml), got tool=${assembledToolName} args=${assembledToolArgs} content=${assembledContent}`,
    );

    const fleetWarm = (await (
      await fetch(`${GATEWAY_PUBLIC_URL}/internal/fleet`, {
        headers: { "x-cluster-token": GATEWAY_CLUSTER_TOKEN },
      })
    ).json()) as { workers: Array<{ workerId: string; providerInstanceId: string }> };
    assert(fleetWarm.workers.length === 1, "Expected 1 warm worker after cold start");
    console.log(
      `    Active Worker: ${fleetWarm.workers[0]!.workerId} (EC2 ${fleetWarm.workers[0]!.providerInstanceId})`,
    );

    console.log("==> [6/9] Sending Warm Follow-Up Request (Sticky KV Prefix Routing)...");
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
          { role: "user", content: "Reply with the exact word READY and nothing else." },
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

    console.log("==> [7/9] Running real `opencode` CLI harness against private gateway...");
    const ocTmpHome = "/tmp/neargpu-opencode-home";
    const ocWorkdir = "/tmp/neargpu-opencode-work";
    await Bun.$`mkdir -p ${ocTmpHome} ${ocWorkdir}`.quiet();
    await Bun.write(
      `${ocWorkdir}/opencode.json`,
      await Bun.file("opencode.json").text(),
    );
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
      stdout: "pipe",
      stderr: "pipe",
    });
    const ocTimer = setTimeout(() => {
      try {
        ocProc.kill("SIGTERM");
      } catch {
        // ignore
      }
    }, 30_000);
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
      "==> [8/9] Running offline `@neargpu/bench` (`local-polyglot`, TS + Rust) against live Metal worker...",
    );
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
      assert(
        await Bun.file(benchRes.scorecardMdPath).exists(),
        "Expected scorecard.md to exist",
      );
    } finally {
      await rm(benchOutDir, { recursive: true, force: true });
    }

    console.log(
      `==> [9/9] Waiting ${IDLE_TIMEOUT_SEC + 4}s for Idle Scale-to-Zero Reaper & verifying streamed SSE usage telemetry...`,
    );
    await Bun.sleep((IDLE_TIMEOUT_SEC + 4) * 1000);

    const fleetAfter = (await (
      await fetch(`${GATEWAY_PUBLIC_URL}/internal/fleet`, {
        headers: { "x-cluster-token": GATEWAY_CLUSTER_TOKEN },
      })
    ).json()) as { workers: unknown[] };
    assert(
      fleetAfter.workers.length === 0,
      `Expected 0 workers after idle scale-down, found ${fleetAfter.workers.length}`,
    );

    const keyUsageData = (await (
      await fetch(
        `${CONTROL_PLANE_URL}/api/v1/usage?apiKeyId=${encodeURIComponent(apiKeyId)}&limit=50`,
      )
    ).json()) as {
      usage: Array<{
        promptTokens: number;
        completionTokens: number;
        ttftMs: number;
        coldStartMs: number;
      }>;
    };
    assert(
      keyUsageData.usage.length >= 3,
      `Expected >=3 usage events for primary key, got ${keyUsageData.usage.length}`,
    );
    const coldStreamEvent = keyUsageData.usage.find((u) => u.coldStartMs > 0);
    assert(
      coldStreamEvent !== undefined,
      "Expected cold-start streaming SSE event in usage telemetry",
    );
    assert(
      coldStreamEvent.promptTokens > 0 &&
        coldStreamEvent.completionTokens > 0 &&
        coldStreamEvent.ttftMs > 0,
      `Expected non-zero promptTokens, completionTokens, and ttftMs on cold-start SSE event, got ${JSON.stringify(coldStreamEvent)}`,
    );

    const usageData = (await (
      await fetch(`${CONTROL_PLANE_URL}/api/v1/usage?limit=200`)
    ).json()) as { usage: unknown[] };

    console.log(
      `\n✅ ALL OFFLINE END-TO-END & BENCHMARK CHECKS PASSED! (${usageData.usage.length} total usage events recorded with exact SSE tokens & TTFT, scaled cleanly 0 -> 1 -> 0)`,
    );
  } finally {
    await cleanup();
  }
}

await main();
