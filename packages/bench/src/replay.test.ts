import { describe, expect, test } from "bun:test";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runBenchCli } from "./cli.ts";
import { loadSessionReplayFixture, parseStreamsSpec } from "./replay.ts";
import { runBenchmark } from "./runner.ts";
import type { BenchmarkScorecard, SessionReplayReport } from "./types.ts";

describe("@neargpu/bench dynamic contextLength, engine telemetry & multi-stream session-replay", () => {
  test("parseStreamsSpec and loadSessionReplayFixture handle tiers and recorded message transcripts", async () => {
    expect(parseStreamsSpec(undefined)).toEqual([1, 2, 4]);
    expect(parseStreamsSpec("1, 2, 4, 2")).toEqual([1, 2, 4]);
    expect(() => parseStreamsSpec("0")).toThrow();
    expect(() => parseStreamsSpec("abc")).toThrow();

    const dir = await mkdtemp(join(tmpdir(), "ngpu-replay-fixture-"));
    try {
      const transcriptPath = join(dir, "recorded.json");
      await writeFile(
        transcriptPath,
        JSON.stringify({
          id: "recorded-agent-session",
          messages: [
            { role: "system", content: "You are a coding assistant." },
            { role: "user", content: "Read the cache module." },
            { role: "assistant", content: "Reading src/cache.ts now." },
            { role: "user", content: "Fix the off-by-one expiry check." },
            { role: "assistant", content: "Updated > to >=." },
          ],
        }),
        "utf8",
      );
      const fixture = await loadSessionReplayFixture(transcriptPath);
      expect(fixture.id).toBe("recorded-agent-session");
      expect(fixture.system).toBe("You are a coding assistant.");
      expect(fixture.turns).toHaveLength(2);
      expect(fixture.turns[0]?.[0]?.content).toBe("Read the cache module.");
      expect(fixture.turns[1]?.[0]?.content).toBe("Fix the off-by-one expiry check.");
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });

  test("propagates catalog 131072 contextLength and --context-length override to opencode, pi, and fx configs", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-bench-ctx-"));
    const dumpDir = join(tmp, "captured-configs");
    const mockBin = join(tmp, "capture-harness.sh");
    await writeFile(
      mockBin,
      [
        "#!/usr/bin/env bash",
        "set -e",
        `mkdir -p "${dumpDir}"`,
        `if [ -f "$HOME/.config/opencode/opencode.json" ]; then cp "$HOME/.config/opencode/opencode.json" "${dumpDir}/opencode.json"; fi`,
        `if [ -f "$HOME/.pi/agent/models.json" ]; then cp "$HOME/.pi/agent/models.json" "${dumpDir}/pi-models.json"; fi`,
        `if [ -f "$HOME/.fx/settings.json" ]; then cp "$HOME/.fx/settings.json" "${dumpDir}/fx-settings.json"; fi`,
        "echo '// patched' >> src/lib.rs",
      ].join("\n"),
      "utf8",
    );
    await chmod(mockBin, 0o755);

    const cpServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/api/v1/models") {
          return Response.json({
            models: [
              {
                id: "qwen-128k",
                engine: "splash",
                engineConfig: {
                  contextLength: 131072,
                  toolCallGrammar: true,
                  cacheReuseTokens: 256,
                  extraArgs: ["--kv-quant", "q8"],
                },
              },
            ],
          });
        }
        if (url.pathname === "/api/v1/usage") {
          return Response.json({ usage: [] });
        }
        return new Response("Not Found", { status: 404 });
      },
    });

    try {
      const taskOverride = [
        {
          instanceId: "ctx-probe",
          language: "rust" as const,
          problemStatement: "Probe harness config",
          workspaceFiles: { "src/lib.rs": "pub fn ok() -> bool { true }\n" },
          testCommand: ["true"],
        },
      ];

      for (const harness of ["opencode", "pi", "fx"] as const) {
        await runBenchmark({
          suite: "local-polyglot",
          harness,
          modelId: "qwen-128k",
          gatewayUrl: "http://127.0.0.1:8080",
          controlPlaneUrl: `http://127.0.0.1:${cpServer.port}`,
          apiKey: "ngpu_sk_ctx_probe",
          apiKeyId: "key-ctx",
          token: "a-login",
          tasksOverride: taskOverride,
          binaryOverride: mockBin,
          outputDir: join(tmp, `out-${harness}`),
          usageFlushDelayMs: 5,
        });
      }

      const opencodeCfg = JSON.parse(await readFile(join(dumpDir, "opencode.json"), "utf8")) as {
        compaction: { background: boolean };
        provider: {
          neargpu: { models: Record<string, { limit: { context: number; output: number } }> };
        };
      };
      expect(opencodeCfg.compaction.background).toBe(false);
      expect(opencodeCfg.provider.neargpu.models["qwen-128k"]?.limit.context).toBe(131072);

      const piCfg = JSON.parse(await readFile(join(dumpDir, "pi-models.json"), "utf8")) as {
        providers: { neargpu: { models: Array<{ contextWindow: number }> } };
      };
      expect(piCfg.providers.neargpu.models[0]?.contextWindow).toBe(131072);

      const fxCfg = JSON.parse(await readFile(join(dumpDir, "fx-settings.json"), "utf8")) as {
        providers: {
          neargpu: { model_metadata: Record<string, { context_window: number }> };
        };
      };
      expect(fxCfg.providers.neargpu.model_metadata["qwen-128k"]?.context_window).toBe(131072);

      // Explicit contextLength override supersedes catalog contextLength
      const overrideOut = await runBenchmark({
        suite: "local-polyglot",
        harness: "opencode",
        modelId: "qwen-128k",
        contextLength: 65536,
        gatewayUrl: "http://127.0.0.1:8080",
        controlPlaneUrl: `http://127.0.0.1:${cpServer.port}`,
        apiKey: "ngpu_sk_ctx_probe",
        apiKeyId: "key-ctx",
        token: "a-login",
        tasksOverride: taskOverride,
        binaryOverride: mockBin,
        outputDir: join(tmp, "out-override"),
        usageFlushDelayMs: 5,
      });
      const overriddenOpenCode = JSON.parse(
        await readFile(join(dumpDir, "opencode.json"), "utf8"),
      ) as {
        provider: {
          neargpu: { models: Record<string, { limit: { context: number } }> };
        };
      };
      expect(overriddenOpenCode.provider.neargpu.models["qwen-128k"]?.limit.context).toBe(65536);
      expect(overrideOut.scorecard.engine).toBe("splash");
      expect(overrideOut.scorecard.engineConfig?.contextLength).toBe(65536);
    } finally {
      cpServer.stop(true);
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("executes --suite session-replay across 1, 2, and 4 concurrent streams and writes replay.json + enriched scorecard", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "ngpu-bench-replay-"));
    const outDir = join(tmp, "replay-out");
    const recordedUsage: Array<Record<string, unknown>> = [];

    const cpServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/api/auth/sign-up/email") {
          return Response.json(
            { token: "sess-replay" },
            { headers: { "set-auth-token": "sess-replay" } },
          );
        }
        if (url.pathname === "/api/v1/keys") {
          return Response.json({ id: "key-replay-1", rawKey: "ngpu_sk_replay_1" }, { status: 201 });
        }
        if (url.pathname === "/api/v1/models") {
          return Response.json({
            models: [
              {
                id: "qwen-coder",
                engine: "splash",
                engineConfig: { contextLength: 65536, cacheReuseTokens: 256 },
              },
            ],
          });
        }
        if (url.pathname === "/api/v1/usage") {
          return Response.json({ usage: recordedUsage });
        }
        return new Response("Not Found", { status: 404 });
      },
    });

    let activeInFlight = 0;
    let peakInFlight = 0;
    let totalCalls = 0;
    const messageCountsSeen: number[] = [];

    const gwServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        expect(req.headers.get("authorization")).toBe("Bearer ngpu_sk_replay_1");
        const body = (await req.json()) as {
          messages: Array<{ role: string; content?: string }>;
          stream?: boolean;
        };
        expect(body.stream).toBe(true);
        messageCountsSeen.push(body.messages.length);

        totalCalls += 1;
        const callNum = totalCalls;
        activeInFlight += 1;
        if (activeInFlight > peakInFlight) {
          peakInFlight = activeInFlight;
        }

        await Bun.sleep(15);
        activeInFlight -= 1;

        const isFirstCold = callNum === 1;
        const promptTokens = 200 + body.messages.length * 40;
        const cachedTokens = isFirstCold ? 0 : promptTokens - 60;
        const completionTokens = 24;

        recordedUsage.push({
          apiKeyId: "key-replay-1",
          modelId: "qwen-coder",
          providerId: "mac-studio",
          engine: "splash",
          engineVersion: "splash/0.4.2",
          promptTokens,
          completionTokens,
          cachedTokens,
          promptTokPerSec: 2100.5,
          generationTokPerSec: 78.4,
          ttftMs: isFirstCold ? 320 : 28,
          coldStartMs: isFirstCold ? 290 : 0,
          totalLatencyMs: isFirstCold ? 520 : 190,
        });

        const sse = [
          ...(isFirstCold ? [": keepalive waking private gpu worker\n\n"] : []),
          `data: ${JSON.stringify({
            system_fingerprint: "splash/0.4.2",
            choices: [{ delta: { content: `Turn reply #${callNum}` } }],
          })}\n\n`,
          `data: ${JSON.stringify({
            choices: [],
            usage: {
              prompt_tokens: promptTokens,
              completion_tokens: completionTokens,
              prompt_tokens_details: { cached_tokens: cachedTokens },
            },
            timings: {
              prompt_per_second: 2100.5,
              predicted_per_second: 78.4,
            },
          })}\n\n`,
          "data: [DONE]\n\n",
        ].join("");

        return new Response(sse, {
          headers: { "Content-Type": "text/event-stream" },
        });
      },
    });

    try {
      const code = await runBenchCli([
        "--suite",
        "session-replay",
        "--streams",
        "1,2,4",
        "--model",
        "qwen-coder",
        "--provider",
        "mac-studio",
        "--gateway-url",
        `http://127.0.0.1:${gwServer.port}`,
        "--control-plane-url",
        `http://127.0.0.1:${cpServer.port}`,
        "--out-dir",
        outDir,
      ]);
      expect(code).toBe(0);

      // (1 + 2 + 4) streams * 3 turns = 21 total streamed requests
      expect(totalCalls).toBe(21);
      expect(peakInFlight).toBeGreaterThanOrEqual(2);
      // Multi-turn history grows from 2 messages (system + user1) -> 4 -> 6
      expect(messageCountsSeen).toContain(2);
      expect(messageCountsSeen).toContain(4);
      expect(messageCountsSeen).toContain(6);

      const replay = JSON.parse(
        await readFile(join(outDir, "replay.json"), "utf8"),
      ) as SessionReplayReport;
      expect(replay.engine).toBe("splash");
      expect(replay.engineVersion).toBe("splash/0.4.2");
      expect(replay.tiers.map((t) => t.streams)).toEqual([1, 2, 4]);
      expect(replay.tiers[0]?.completedRequests).toBe(3);
      expect(replay.tiers[1]?.completedRequests).toBe(6);
      expect(replay.tiers[2]?.completedRequests).toBe(12);
      expect(replay.tiers[2]?.cachedTokens).toBeGreaterThan(0);
      expect(replay.tiers[2]?.clusterGenerationTokPerSec).toBeGreaterThan(0);

      const scorecard = JSON.parse(
        await readFile(join(outDir, "scorecard.json"), "utf8"),
      ) as BenchmarkScorecard;
      expect(scorecard.passRatePct).toBe(100);
      expect(scorecard.engine).toBe("splash");
      expect(scorecard.engineVersion).toBe("splash/0.4.2");
      expect(scorecard.engineConfig?.contextLength).toBe(65536);
      expect(scorecard.telemetry.cachedTokens).toBeGreaterThan(0);
      expect(scorecard.telemetry.avgWarmTtftMs).toBe(28);
      expect(scorecard.telemetry.avgPromptTokPerSec).toBe(2100.5);
      expect(scorecard.telemetry.avgGenerationTokPerSec).toBe(78.4);

      const md = await readFile(join(outDir, "scorecard.md"), "utf8");
      expect(md).toContain("## Multi-Stream Session Replay");
      expect(md).toContain("`splash` (`splash/0.4.2`)");
      expect(md).toContain("2100.5 tok/s");
      expect(md).toContain("78.4 tok/s");
    } finally {
      gwServer.stop(true);
      cpServer.stop(true);
      await rm(tmp, { recursive: true, force: true });
    }
  });
});
