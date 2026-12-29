import { describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runBenchCli } from "./cli.ts";
import { compareScorecards, renderComparisonMarkdown } from "./compare.ts";
import type { BenchmarkScorecard } from "./types.ts";

function makeScorecard(overrides: {
  runId: string;
  modelId: string;
  passRatePct: number;
  resolvedIds: string[];
  allIds: string[];
  avgTtftMs?: number;
  promptTokens?: number;
  completionTokens?: number;
}): BenchmarkScorecard {
  const resolvedSet = new Set(overrides.resolvedIds);
  const promptTokens = overrides.promptTokens ?? 1000;
  const completionTokens = overrides.completionTokens ?? 400;

  return {
    runId: overrides.runId,
    suite: "local-polyglot",
    harness: "agent-loop",
    modelId: overrides.modelId,
    gatewayUrl: "http://127.0.0.1:8080",
    startedAt: "2026-12-14T10:00:00.000Z",
    completedAt: "2026-12-14T10:01:00.000Z",
    totalTasks: overrides.allIds.length,
    resolvedTasks: overrides.resolvedIds.length,
    passRatePct: overrides.passRatePct,
    failureTaxonomy: {
      empty_patch: 0,
      apply_failed: 0,
      test_failed: overrides.allIds.length - overrides.resolvedIds.length,
      timeout: 0,
      harness_error: 0,
    },
    telemetry: {
      eventsCount: 4,
      promptTokens,
      completionTokens,
      totalTokens: promptTokens + completionTokens,
      avgTtftMs: overrides.avgTtftMs ?? 240,
      maxColdStartMs: 650,
      totalGatewayLatencyMs: 2400,
    },
    results: overrides.allIds.map((id) => ({
      instanceId: id,
      language: id.includes("rust") ? "rust" : "typescript",
      status: resolvedSet.has(id) ? "resolved" : "test_failed",
      resolved: resolvedSet.has(id),
      modelPatch: "diff --git a/x b/x",
      durationMs: 500,
      turns: 2,
      graderOutput: "ok",
    })),
  };
}

describe("@neargpu/bench scorecard comparison & promotion gate", () => {
  test("passes when candidate preserves or improves % Resolved and reports newly resolved & latency deltas", () => {
    const baseline = makeScorecard({
      runId: "run-base",
      modelId: "qwen-coder",
      passRatePct: 50,
      resolvedIds: ["ts-task-1"],
      allIds: ["ts-task-1", "rust-task-2"],
      avgTtftMs: 280,
      promptTokens: 1200,
      completionTokens: 500,
    });

    const candidate = makeScorecard({
      runId: "run-cand-spec-lora",
      modelId: "qwen-coder-spec-lora",
      passRatePct: 100,
      resolvedIds: ["ts-task-1", "rust-task-2"],
      allIds: ["ts-task-1", "rust-task-2"],
      avgTtftMs: 190,
      promptTokens: 1150,
      completionTokens: 420,
    });

    const comp = compareScorecards(
      {
        ...baseline,
        engine: "llama-server",
        telemetry: {
          ...baseline.telemetry,
          avgWarmTtftMs: 120,
          cachedTokens: 400,
          cacheHitPct: 33.3,
          avgPromptTokPerSec: 950,
          avgGenerationTokPerSec: 42.5,
        },
      },
      {
        ...candidate,
        engine: "splash",
        telemetry: {
          ...candidate.telemetry,
          avgWarmTtftMs: 65,
          cachedTokens: 820,
          cacheHitPct: 71.3,
          avgPromptTokPerSec: 2150,
          avgGenerationTokPerSec: 79.5,
        },
      },
      {
        maxRegressionPct: 0,
      },
    );
    expect(comp.passed).toBe(true);
    expect(comp.baselineEngine).toBe("llama-server");
    expect(comp.candidateEngine).toBe("splash");
    expect(comp.passRateDeltaPct).toBe(50);
    expect(comp.newlyResolved).toEqual(["rust-task-2"]);
    expect(comp.regressedInstances).toEqual([]);
    expect(comp.ttftDeltaMs).toBe(-90);
    expect(comp.warmTtftDeltaMs).toBe(-55);
    expect(comp.cachedTokensDelta).toBe(420);
    expect(comp.cacheHitPctDelta).toBe(38);
    expect(comp.promptTokPerSecDelta).toBe(1200);
    expect(comp.generationTokPerSecDelta).toBe(37);
    expect(comp.promptTokensDelta).toBe(-50);
    expect(comp.completionTokensDelta).toBe(-80);

    const md = renderComparisonMarkdown(comp);
    expect(md).toContain("# Benchmark Promotion Gate — PASSED");
    expect(md).toContain("`llama-server`");
    expect(md).toContain("`splash`");
    expect(md).toContain("+1200 tok/s");
    expect(md).toContain("+37 tok/s");
    expect(md).toContain("`rust-task-2`");
  });

  test("fails when candidate regresses beyond maxRegressionPct and CLI returns non-zero exit code", async () => {
    const dir = await mkdtemp(join(tmpdir(), "ngpu-bench-compare-"));
    try {
      const baseline = makeScorecard({
        runId: "run-base-50",
        modelId: "qwen-coder",
        passRatePct: 50,
        resolvedIds: ["ts-task-1"],
        allIds: ["ts-task-1", "rust-task-2"],
      });
      const regressed = makeScorecard({
        runId: "run-bad-quant",
        modelId: "qwen-coder-q2",
        passRatePct: 0,
        resolvedIds: [],
        allIds: ["ts-task-1", "rust-task-2"],
      });

      const compStrict = compareScorecards(baseline, regressed, {
        maxRegressionPct: 0,
      });
      expect(compStrict.passed).toBe(false);
      expect(compStrict.passRateDeltaPct).toBe(-50);
      expect(compStrict.regressedInstances).toEqual(["ts-task-1"]);

      const basePath = join(dir, "baseline.json");
      const candPath = join(dir, "candidate.json");
      const outDir = join(dir, "out");
      await writeFile(basePath, JSON.stringify(baseline), "utf8");
      await writeFile(candPath, JSON.stringify(regressed), "utf8");

      const failCode = await runBenchCli([
        "--baseline",
        basePath,
        "--candidate",
        candPath,
        "--max-regression-pct",
        "0",
        "--out-dir",
        outDir,
      ]);
      expect(failCode).toBe(1);

      const writtenComp = JSON.parse(await readFile(join(outDir, "comparison.json"), "utf8")) as {
        passed: boolean;
        regressedInstances: string[];
      };
      expect(writtenComp.passed).toBe(false);
      expect(writtenComp.regressedInstances).toEqual(["ts-task-1"]);

      const toleratedCode = await runBenchCli([
        "--baseline",
        basePath,
        "--candidate",
        candPath,
        "--max-regression-pct",
        "50",
      ]);
      expect(toleratedCode).toBe(0);
    } finally {
      await rm(dir, { recursive: true, force: true });
    }
  });
});
