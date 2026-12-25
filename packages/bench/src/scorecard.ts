import { mkdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { writePredictionsJsonl } from "./swebench.ts";
import type {
  BenchmarkScorecard,
  FailureCategory,
  HarnessKind,
  SuiteKind,
  SweBenchPrediction,
  TaskEvaluationResult,
  TelemetrySummary,
} from "./types.ts";

interface UsageEventRow {
  apiKeyId?: string | null;
  modelId: string;
  promptTokens: number;
  completionTokens: number;
  ttftMs?: number;
  coldStartMs: number;
  totalLatencyMs: number;
}

export interface ProvisionedBenchKey {
  apiKeyId: string;
  apiKey: string;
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
  let ttftSum = 0;
  let ttftCount = 0;
  let maxColdStartMs = 0;
  let totalGatewayLatencyMs = 0;

  for (const r of rows) {
    promptTokens += r.promptTokens ?? 0;
    completionTokens += r.completionTokens ?? 0;
    const ttft = r.ttftMs ?? 0;
    if (ttft > 0) {
      ttftSum += ttft;
      ttftCount += 1;
    }
    if ((r.coldStartMs ?? 0) > maxColdStartMs) {
      maxColdStartMs = r.coldStartMs ?? 0;
    }
    totalGatewayLatencyMs += r.totalLatencyMs ?? 0;
  }

  return {
    eventsCount: rows.length,
    promptTokens,
    completionTokens,
    totalTokens: promptTokens + completionTokens,
    avgTtftMs: ttftCount > 0 ? Math.round(ttftSum / ttftCount) : 0,
    maxColdStartMs,
    totalGatewayLatencyMs,
  };
}

export function buildBenchmarkScorecard(params: {
  runId: string;
  suite: SuiteKind;
  harness: HarnessKind;
  modelId: string;
  providerId?: string;
  gatewayUrl: string;
  startedAt: string;
  completedAt: string;
  results: TaskEvaluationResult[];
  telemetry: TelemetrySummary;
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

  return {
    runId: params.runId,
    suite: params.suite,
    harness: params.harness,
    modelId: params.modelId,
    ...(params.providerId ? { providerId: params.providerId } : {}),
    gatewayUrl: params.gatewayUrl,
    startedAt: params.startedAt,
    completedAt: params.completedAt,
    totalTasks,
    resolvedTasks,
    passRatePct,
    failureTaxonomy,
    telemetry: params.telemetry,
    results: params.results,
  };
}

export function renderScorecardMarkdown(scorecard: BenchmarkScorecard): string {
  const lines: string[] = [
    `# Benchmark Scorecard — \`${scorecard.modelId}\` (\`${scorecard.suite}\`)`,
    "",
    `- **Run ID:** \`${scorecard.runId}\``,
    `- **Harness:** \`${scorecard.harness}\``,
    ...(scorecard.providerId ? [`- **Provider:** \`${scorecard.providerId}\``] : []),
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
    `| **Completion Tokens** | ${scorecard.telemetry.completionTokens} |`,
    `| **Total Tokens** | ${scorecard.telemetry.totalTokens} |`,
    `| **Average TTFT** | ${scorecard.telemetry.avgTtftMs} ms |`,
    `| **Max Cold-Start Latency** | ${scorecard.telemetry.maxColdStartMs} ms |`,
    `| **Total Gateway Latency** | ${scorecard.telemetry.totalGatewayLatencyMs} ms |`,
    "",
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
  ];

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
