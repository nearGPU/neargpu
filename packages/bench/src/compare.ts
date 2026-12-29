import { readFile, mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { BenchmarkScorecard } from "./types.ts";

export interface CompareScorecardsOptions {
  /** Maximum allowed drop in `passRatePct` (percentage points, default `0`). */
  maxRegressionPct?: number;
}

export interface ScorecardComparison {
  passed: boolean;
  maxRegressionPct: number;
  baselineRunId: string;
  candidateRunId: string;
  baselineModelId: string;
  candidateModelId: string;
  baselineEngine?: string;
  candidateEngine?: string;
  baselinePassRatePct: number;
  candidatePassRatePct: number;
  passRateDeltaPct: number;
  newlyResolved: string[];
  regressedInstances: string[];
  ttftDeltaMs: number;
  warmTtftDeltaMs: number;
  coldStartDeltaMs: number;
  totalGatewayLatencyDeltaMs: number;
  promptTokensDelta: number;
  completionTokensDelta: number;
  totalTokensDelta: number;
  cachedTokensDelta: number;
  cacheHitPctDelta: number;
  promptTokPerSecDelta: number;
  generationTokPerSecDelta: number;
}

export async function loadScorecardFile(path: string): Promise<BenchmarkScorecard> {
  const raw = await readFile(path, "utf8");
  const parsed = JSON.parse(raw) as Partial<BenchmarkScorecard>;
  if (
    typeof parsed !== "object" ||
    parsed === null ||
    typeof parsed.passRatePct !== "number" ||
    !Array.isArray(parsed.results) ||
    typeof parsed.telemetry !== "object" ||
    parsed.telemetry === null
  ) {
    throw new Error(`Invalid BenchmarkScorecard JSON at '${path}'`);
  }
  return parsed as BenchmarkScorecard;
}

export function compareScorecards(
  baseline: BenchmarkScorecard,
  candidate: BenchmarkScorecard,
  options: CompareScorecardsOptions = {},
): ScorecardComparison {
  const maxRegressionPct = options.maxRegressionPct ?? 0;
  if (!Number.isFinite(maxRegressionPct) || maxRegressionPct < 0) {
    throw new Error("maxRegressionPct must be a non-negative finite number");
  }

  const candidateById = new Map(candidate.results.map((r) => [r.instanceId, r] as const));

  const newlyResolved: string[] = [];
  const regressedInstances: string[] = [];

  for (const baseRes of baseline.results) {
    const candRes = candidateById.get(baseRes.instanceId);
    const baseOk = baseRes.resolved || baseRes.status === "resolved";
    const candOk = Boolean(candRes && (candRes.resolved || candRes.status === "resolved"));

    if (baseOk && !candOk) {
      regressedInstances.push(baseRes.instanceId);
    } else if (!baseOk && candOk) {
      newlyResolved.push(baseRes.instanceId);
    }
  }

  const passRateDeltaPct = Number((candidate.passRatePct - baseline.passRatePct).toFixed(2));
  const minAllowedPassRate = baseline.passRatePct - maxRegressionPct;
  const passed = candidate.passRatePct + 1e-9 >= minAllowedPassRate;

  const baseEngine = baseline.engine ?? baseline.telemetry.engine;
  const candEngine = candidate.engine ?? candidate.telemetry.engine;
  const baseWarmTtft = baseline.telemetry.avgWarmTtftMs ?? baseline.telemetry.avgTtftMs ?? 0;
  const candWarmTtft = candidate.telemetry.avgWarmTtftMs ?? candidate.telemetry.avgTtftMs ?? 0;

  return {
    passed,
    maxRegressionPct,
    baselineRunId: baseline.runId,
    candidateRunId: candidate.runId,
    baselineModelId: baseline.modelId,
    candidateModelId: candidate.modelId,
    ...(baseEngine ? { baselineEngine: baseEngine } : {}),
    ...(candEngine ? { candidateEngine: candEngine } : {}),
    baselinePassRatePct: baseline.passRatePct,
    candidatePassRatePct: candidate.passRatePct,
    passRateDeltaPct,
    newlyResolved,
    regressedInstances,
    ttftDeltaMs: (candidate.telemetry.avgTtftMs ?? 0) - (baseline.telemetry.avgTtftMs ?? 0),
    warmTtftDeltaMs: candWarmTtft - baseWarmTtft,
    coldStartDeltaMs:
      (candidate.telemetry.maxColdStartMs ?? 0) - (baseline.telemetry.maxColdStartMs ?? 0),
    totalGatewayLatencyDeltaMs:
      (candidate.telemetry.totalGatewayLatencyMs ?? 0) -
      (baseline.telemetry.totalGatewayLatencyMs ?? 0),
    promptTokensDelta:
      (candidate.telemetry.promptTokens ?? 0) - (baseline.telemetry.promptTokens ?? 0),
    completionTokensDelta:
      (candidate.telemetry.completionTokens ?? 0) - (baseline.telemetry.completionTokens ?? 0),
    totalTokensDelta:
      (candidate.telemetry.totalTokens ?? 0) - (baseline.telemetry.totalTokens ?? 0),
    cachedTokensDelta:
      (candidate.telemetry.cachedTokens ?? 0) - (baseline.telemetry.cachedTokens ?? 0),
    cacheHitPctDelta: Number(
      ((candidate.telemetry.cacheHitPct ?? 0) - (baseline.telemetry.cacheHitPct ?? 0)).toFixed(1),
    ),
    promptTokPerSecDelta: Number(
      (
        (candidate.telemetry.avgPromptTokPerSec ?? 0) - (baseline.telemetry.avgPromptTokPerSec ?? 0)
      ).toFixed(1),
    ),
    generationTokPerSecDelta: Number(
      (
        (candidate.telemetry.avgGenerationTokPerSec ?? 0) -
        (baseline.telemetry.avgGenerationTokPerSec ?? 0)
      ).toFixed(1),
    ),
  };
}

function formatSigned(value: number, suffix = ""): string {
  const prefix = value > 0 ? "+" : "";
  return `${prefix}${value}${suffix}`;
}

export function renderComparisonMarkdown(comp: ScorecardComparison): string {
  const verdict = comp.passed ? "PASSED" : "FAILED";
  const baseLabel = comp.baselineEngine
    ? `\`${comp.baselineModelId}\` (\`${comp.baselineEngine}\`, run \`${comp.baselineRunId}\`)`
    : `\`${comp.baselineModelId}\` (run \`${comp.baselineRunId}\`)`;
  const candLabel = comp.candidateEngine
    ? `\`${comp.candidateModelId}\` (\`${comp.candidateEngine}\`, run \`${comp.candidateRunId}\`)`
    : `\`${comp.candidateModelId}\` (run \`${comp.candidateRunId}\`)`;
  const lines: string[] = [
    `# Benchmark Promotion Gate — ${verdict}`,
    "",
    `- **Baseline:** ${baseLabel}`,
    `- **Candidate:** ${candLabel}`,
    `- **Max Allowed Regression:** \`${comp.maxRegressionPct.toFixed(2)}%\``,
    "",
    "## Delta Summary",
    "",
    "| Metric | Baseline | Candidate | Delta |",
    "| :--- | :--- | :--- | :--- |",
    `| **% Resolved** | ${comp.baselinePassRatePct.toFixed(2)}% | ${comp.candidatePassRatePct.toFixed(2)}% | **${formatSigned(Number(comp.passRateDeltaPct.toFixed(2)), "%")}** |`,
    `| **Average TTFT Delta** | — | — | ${formatSigned(comp.ttftDeltaMs, " ms")} |`,
    `| **Average Warm TTFT Delta** | — | — | ${formatSigned(comp.warmTtftDeltaMs, " ms")} |`,
    `| **Max Cold-Start Delta** | — | — | ${formatSigned(comp.coldStartDeltaMs, " ms")} |`,
    `| **Prompt Speed Delta** | — | — | ${formatSigned(comp.promptTokPerSecDelta, " tok/s")} |`,
    `| **Generation Speed Delta** | — | — | ${formatSigned(comp.generationTokPerSecDelta, " tok/s")} |`,
    `| **Cached Tokens Delta** | — | — | ${formatSigned(comp.cachedTokensDelta)} (${formatSigned(comp.cacheHitPctDelta, "%")}) |`,
    `| **Prompt Tokens Delta** | — | — | ${formatSigned(comp.promptTokensDelta)} |`,
    `| **Completion Tokens Delta** | — | — | ${formatSigned(comp.completionTokensDelta)} |`,
    `| **Total Tokens Delta** | — | — | ${formatSigned(comp.totalTokensDelta)} |`,
    "",
    `- **Newly Resolved (${comp.newlyResolved.length}):** ${
      comp.newlyResolved.length > 0
        ? comp.newlyResolved.map((id) => `\`${id}\``).join(", ")
        : "none"
    }`,
    `- **Regressed Instances (${comp.regressedInstances.length}):** ${
      comp.regressedInstances.length > 0
        ? comp.regressedInstances.map((id) => `\`${id}\``).join(", ")
        : "none"
    }`,
    "",
  ];
  return lines.join("\n");
}

export async function writeComparisonArtifacts(
  outputDir: string,
  comparison: ScorecardComparison,
): Promise<{ comparisonJsonPath: string; comparisonMdPath: string }> {
  await mkdir(outputDir, { recursive: true });
  const comparisonJsonPath = join(outputDir, "comparison.json");
  const comparisonMdPath = join(outputDir, "comparison.md");
  await writeFile(comparisonJsonPath, `${JSON.stringify(comparison, null, 2)}\n`, "utf8");
  await writeFile(comparisonMdPath, renderComparisonMarkdown(comparison), "utf8");
  return { comparisonJsonPath, comparisonMdPath };
}
