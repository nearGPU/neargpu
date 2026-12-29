import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { writePredictionsJsonl } from "./swebench.ts";
import type {
  BenchmarkScorecard,
  CatalogEngineConfigSnapshot,
  FailureCategory,
  HarnessKind,
  SessionReplayReport,
  SuiteKind,
  SweBenchPrediction,
  TaskEvaluationResult,
  TelemetrySummary,
} from "./types.ts";

interface UsageEventRow {
  apiKeyId?: string | null;
  modelId: string;
  providerId?: string | null;
  engine?: string | null;
  engineVersion?: string | null;
  promptTokens: number;
  completionTokens: number;
  cachedTokens?: number;
  promptTokPerSec?: number;
  generationTokPerSec?: number;
  ttftMs?: number;
  coldStartMs: number;
  totalLatencyMs: number;
}

export interface CatalogModelMetadata {
  engine?: string;
  engineConfig?: CatalogEngineConfigSnapshot;
}

export interface ProvisionedBenchKey {
  apiKeyId: string;
  apiKey: string;
}

export async function fetchCatalogModelMetadata(
  controlPlaneUrl: string,
  modelId: string,
): Promise<CatalogModelMetadata | null> {
  const baseUrl = controlPlaneUrl.replace(/\/+$/, "");
  try {
    const res = await fetch(`${baseUrl}/api/v1/models`);
    if (!res.ok) return null;
    const body = (await res.json()) as {
      models?: Array<{
        id?: string;
        engine?: string;
        engineConfig?: CatalogEngineConfigSnapshot;
      }>;
    };
    const match = (body.models ?? []).find((m) => m.id === modelId);
    if (!match) return null;
    return {
      ...(typeof match.engine === "string" && match.engine.length > 0
        ? { engine: match.engine }
        : {}),
      ...(match.engineConfig && typeof match.engineConfig.contextLength === "number"
        ? { engineConfig: match.engineConfig }
        : {}),
    };
  } catch {
    return null;
  }
}

export async function provisionScopedBenchmarkKey(
  controlPlaneUrl: string,
  modelId: string,
  runId: string,
  providerId?: string,
): Promise<ProvisionedBenchKey> {
  const baseUrl = controlPlaneUrl.replace(/\/+$/, "");
  const email = `bench-${runId}@local.inference`;
  // Nothing signs in again. The scorecard prints the run ID, so it can't be in here.
  const password = crypto.randomUUID();

  const signUpRes = await fetch(`${baseUrl}/api/auth/sign-up/email`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      name: `Benchmark Runner ${runId}`,
      email,
      password,
    }),
  });

  if (signUpRes.status === 403) {
    throw new Error(
      `${baseUrl} creates no new accounts, so this run can't get its own API key. Create one with \`ngpu keys create --models ${modelId}\` and pass it with --api-key <key> --api-key-id <id>.`,
    );
  }
  if (!signUpRes.ok) {
    const txt = await signUpRes.text().catch(() => "");
    throw new Error(`Failed creating benchmark auth session (${signUpRes.status}): ${txt}`);
  }

  const signUpJson = (await signUpRes.json()) as { token?: string };
  const bearer = signUpRes.headers.get("set-auth-token") ?? signUpJson.token;
  if (!bearer) {
    throw new Error("Control plane sign-up did not return a session Bearer token");
  }

  const keyRes = await fetch(`${baseUrl}/api/v1/keys`, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${bearer}`,
    },
    body: JSON.stringify({
      name: `bench-${runId}`,
      allowedModels: [modelId],
      ...(providerId ? { providerId } : {}),
    }),
  });

  if (!keyRes.ok) {
    const txt = await keyRes.text().catch(() => "");
    throw new Error(`Failed issuing scoped benchmark API key (${keyRes.status}): ${txt}`);
  }

  const keyData = (await keyRes.json()) as { id: string; rawKey: string };
  return {
    apiKeyId: keyData.id,
    apiKey: keyData.rawKey,
  };
}

export async function fetchControlPlaneTelemetry(
  controlPlaneUrl: string,
  opts: { apiKeyId?: string; modelId?: string; limit?: number } = {},
): Promise<TelemetrySummary> {
  const baseUrl = controlPlaneUrl.replace(/\/+$/, "");
  const params = new URLSearchParams();
  if (opts.apiKeyId) params.set("apiKeyId", opts.apiKeyId);
  if (opts.modelId) params.set("modelId", opts.modelId);
  params.set("limit", String(opts.limit ?? 500));

  const res = await fetch(`${baseUrl}/api/v1/usage?${params.toString()}`);
  if (!res.ok) {
    throw new Error(`GET /api/v1/usage failed with HTTP ${res.status}`);
  }
  const body = (await res.json()) as { usage?: UsageEventRow[] };
  const rows = body.usage ?? [];

  let promptTokens = 0;
  let completionTokens = 0;
  let cachedTokens = 0;
  let ttftSum = 0;
  let ttftCount = 0;
  let warmOnlyTtftSum = 0;
  let warmOnlyTtftCount = 0;
  let coldAdjustedTtftSum = 0;
  let maxColdStartMs = 0;
  let totalGatewayLatencyMs = 0;
  let promptTpsSum = 0;
  let promptTpsCount = 0;
  let genTpsSum = 0;
  let genTpsCount = 0;
  let observedEngine: string | undefined;
  let observedEngineVersion: string | undefined;

  for (const r of rows) {
    promptTokens += r.promptTokens ?? 0;
    completionTokens += r.completionTokens ?? 0;
    cachedTokens += r.cachedTokens ?? 0;
    if (!observedEngine && typeof r.engine === "string" && r.engine.length > 0) {
      observedEngine = r.engine;
    }
    if (
      !observedEngineVersion &&
      typeof r.engineVersion === "string" &&
      r.engineVersion.length > 0
    ) {
      observedEngineVersion = r.engineVersion;
    }
    const ttft = r.ttftMs ?? 0;
    const cold = r.coldStartMs ?? 0;
    if (ttft > 0) {
      ttftSum += ttft;
      ttftCount += 1;
      if (cold === 0) {
        warmOnlyTtftSum += ttft;
        warmOnlyTtftCount += 1;
      }
      coldAdjustedTtftSum += ttft > cold ? ttft - cold : ttft;
    }
    if (cold > maxColdStartMs) {
      maxColdStartMs = cold;
    }
    if (typeof r.promptTokPerSec === "number" && r.promptTokPerSec > 0) {
      promptTpsSum += r.promptTokPerSec;
      promptTpsCount += 1;
    }
    if (typeof r.generationTokPerSec === "number" && r.generationTokPerSec > 0) {
      genTpsSum += r.generationTokPerSec;
      genTpsCount += 1;
    }
    totalGatewayLatencyMs += r.totalLatencyMs ?? 0;
  }

  const cacheHitPct =
    promptTokens > 0 ? Number(((cachedTokens / promptTokens) * 100).toFixed(1)) : 0;
  const avgTtftMs = ttftCount > 0 ? Math.round(ttftSum / ttftCount) : 0;
  const avgWarmTtftMs =
    warmOnlyTtftCount > 0
      ? Math.round(warmOnlyTtftSum / warmOnlyTtftCount)
      : ttftCount > 0
        ? Math.round(coldAdjustedTtftSum / ttftCount)
        : 0;
  const avgPromptTokPerSec =
    promptTpsCount > 0 ? Number((promptTpsSum / promptTpsCount).toFixed(1)) : 0;
  const avgGenerationTokPerSec = genTpsCount > 0 ? Number((genTpsSum / genTpsCount).toFixed(1)) : 0;

  return {
    eventsCount: rows.length,
    promptTokens,
    completionTokens,
    totalTokens: promptTokens + completionTokens,
    cachedTokens,
    cacheHitPct,
    avgTtftMs,
    avgWarmTtftMs,
    maxColdStartMs,
    totalGatewayLatencyMs,
    avgPromptTokPerSec,
    avgGenerationTokPerSec,
    ...(observedEngine ? { engine: observedEngine } : {}),
    ...(observedEngineVersion ? { engineVersion: observedEngineVersion } : {}),
  };
}

export function buildBenchmarkScorecard(params: {
  runId: string;
  suite: SuiteKind;
  harness: HarnessKind;
  modelId: string;
  providerId?: string;
  engine?: string;
  engineVersion?: string;
  engineConfig?: CatalogEngineConfigSnapshot;
  gatewayUrl: string;
  startedAt: string;
  completedAt: string;
  results: TaskEvaluationResult[];
  telemetry: TelemetrySummary;
  sessionReplay?: SessionReplayReport;
}): BenchmarkScorecard {
  const failureTaxonomy: Record<FailureCategory, number> = {
    empty_patch: 0,
    apply_failed: 0,
    test_failed: 0,
    timeout: 0,
    harness_error: 0,
  };

  let resolvedTasks = 0;
  for (const r of params.results) {
    if (r.status === "resolved") {
      resolvedTasks += 1;
    } else {
      failureTaxonomy[r.status] += 1;
    }
  }

  const totalTasks = params.results.length;
  const passRatePct = totalTasks > 0 ? Number(((resolvedTasks / totalTasks) * 100).toFixed(2)) : 0;
  const resolvedEngine = params.engine ?? params.telemetry.engine;
  const resolvedEngineVersion = params.engineVersion ?? params.telemetry.engineVersion;

  return {
    runId: params.runId,
    suite: params.suite,
    harness: params.harness,
    modelId: params.modelId,
    ...(params.providerId ? { providerId: params.providerId } : {}),
    ...(resolvedEngine ? { engine: resolvedEngine } : {}),
    ...(resolvedEngineVersion ? { engineVersion: resolvedEngineVersion } : {}),
    ...(params.engineConfig ? { engineConfig: params.engineConfig } : {}),
    gatewayUrl: params.gatewayUrl,
    startedAt: params.startedAt,
    completedAt: params.completedAt,
    totalTasks,
    resolvedTasks,
    passRatePct,
    failureTaxonomy,
    telemetry: params.telemetry,
    ...(params.sessionReplay ? { sessionReplay: params.sessionReplay } : {}),
    results: params.results,
  };
}

export function renderScorecardMarkdown(scorecard: BenchmarkScorecard): string {
  const cachedTokens = scorecard.telemetry.cachedTokens ?? 0;
  const cacheHitPct = scorecard.telemetry.cacheHitPct ?? 0;
  const avgWarmTtftMs = scorecard.telemetry.avgWarmTtftMs ?? scorecard.telemetry.avgTtftMs;
  const avgPromptTps = scorecard.telemetry.avgPromptTokPerSec ?? 0;
  const avgGenTps = scorecard.telemetry.avgGenerationTokPerSec ?? 0;

  const lines: string[] = [
    `# Benchmark Scorecard — \`${scorecard.modelId}\` (\`${scorecard.suite}\`)`,
    "",
    `- **Run ID:** \`${scorecard.runId}\``,
    `- **Harness:** \`${scorecard.harness}\``,
    ...(scorecard.providerId ? [`- **Provider:** \`${scorecard.providerId}\``] : []),
    ...(scorecard.engine
      ? [
          `- **Engine:** \`${scorecard.engine}\`${scorecard.engineVersion ? ` (\`${scorecard.engineVersion}\`)` : ""}`,
        ]
      : []),
    ...(scorecard.engineConfig
      ? [
          `- **Context Length:** \`${scorecard.engineConfig.contextLength}\`${
            scorecard.engineConfig.extraArgs && scorecard.engineConfig.extraArgs.length > 0
              ? ` | **Extra Args:** \`${scorecard.engineConfig.extraArgs.join(" ")}\``
              : ""
          }`,
        ]
      : []),
    `- **Gateway:** \`${scorecard.gatewayUrl}\``,
    `- **Window:** \`${scorecard.startedAt}\` → \`${scorecard.completedAt}\``,
    "",
    "## Summary Metrics",
    "",
    "| Metric | Value |",
    "| :--- | :--- |",
    `| **% Resolved** | **${scorecard.passRatePct.toFixed(2)}%** (${scorecard.resolvedTasks}/${scorecard.totalTasks}) |`,
    `| **Inference Requests** | ${scorecard.telemetry.eventsCount} |`,
    `| **Prompt Tokens** | ${scorecard.telemetry.promptTokens} |`,
    `| **Cached Prompt Tokens** | ${cachedTokens} (${cacheHitPct.toFixed(1)}%) |`,
    `| **Completion Tokens** | ${scorecard.telemetry.completionTokens} |`,
    `| **Total Tokens** | ${scorecard.telemetry.totalTokens} |`,
    `| **Average TTFT** | ${scorecard.telemetry.avgTtftMs} ms |`,
    `| **Average Warm TTFT** | ${avgWarmTtftMs} ms |`,
    `| **Max Cold-Start Latency** | ${scorecard.telemetry.maxColdStartMs} ms |`,
    `| **Average Prompt Speed** | ${avgPromptTps > 0 ? `${avgPromptTps.toFixed(1)} tok/s` : "n/a"} |`,
    `| **Average Generation Speed** | ${avgGenTps > 0 ? `${avgGenTps.toFixed(1)} tok/s` : "n/a"} |`,
    `| **Total Gateway Latency** | ${scorecard.telemetry.totalGatewayLatencyMs} ms |`,
    "",
  ];

  if (scorecard.sessionReplay && scorecard.sessionReplay.tiers.length > 0) {
    lines.push(
      "## Multi-Stream Session Replay",
      "",
      "| Streams | Requests | Cold TTFT | Warm TTFT (avg / p50) | Cached Tokens | Prompt tok/s | Stream Gen tok/s | Cluster Gen tok/s |",
      "| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |",
    );
    for (const tier of scorecard.sessionReplay.tiers) {
      lines.push(
        `| \`${tier.streams}\` | ${tier.completedRequests}/${tier.totalRequests} | ${tier.coldTtftMs} ms | ${tier.avgWarmTtftMs} ms / ${tier.p50WarmTtftMs} ms | ${tier.cachedTokens} (${tier.cacheHitPct.toFixed(1)}%) | ${tier.avgPromptTokPerSec.toFixed(1)} | ${tier.avgGenerationTokPerSec.toFixed(1)} | **${tier.clusterGenerationTokPerSec.toFixed(1)}** |`,
      );
    }
    lines.push("");
  }

  lines.push(
    "## Failure Taxonomy",
    "",
    "| Category | Count |",
    "| :--- | :--- |",
    `| \`empty_patch\` | ${scorecard.failureTaxonomy.empty_patch} |`,
    `| \`apply_failed\` | ${scorecard.failureTaxonomy.apply_failed} |`,
    `| \`test_failed\` | ${scorecard.failureTaxonomy.test_failed} |`,
    `| \`timeout\` | ${scorecard.failureTaxonomy.timeout} |`,
    `| \`harness_error\` | ${scorecard.failureTaxonomy.harness_error} |`,
    "",
    "## Instance Results",
    "",
    "| Instance ID | Language | Status | Turns | Duration (ms) |",
    "| :--- | :--- | :--- | :--- | :--- |",
  );

  for (const r of scorecard.results) {
    lines.push(
      `| \`${r.instanceId}\` | \`${r.language}\` | \`${r.status}\` | ${r.turns} | ${r.durationMs} |`,
    );
  }
  lines.push("");
  return lines.join("\n");
}

export async function writeBenchmarkArtifacts(
  outputDir: string,
  scorecard: BenchmarkScorecard,
  predictions: SweBenchPrediction[],
): Promise<{
  predictionsPath: string;
  scorecardJsonPath: string;
  scorecardMdPath: string;
}> {
  await mkdir(outputDir, { recursive: true });
  const predictionsPath = join(outputDir, "predictions.jsonl");
  const scorecardJsonPath = join(outputDir, "scorecard.json");
  const scorecardMdPath = join(outputDir, "scorecard.md");

  await writePredictionsJsonl(predictionsPath, predictions);
  await writeFile(scorecardJsonPath, `${JSON.stringify(scorecard, null, 2)}\n`, "utf8");
  await writeFile(scorecardMdPath, renderScorecardMarkdown(scorecard), "utf8");

  return { predictionsPath, scorecardJsonPath, scorecardMdPath };
}
