import { parseArgs } from "node:util";
import { loadConfig } from "../../cli/src/config.ts";
import { compareScorecards, loadScorecardFile, writeComparisonArtifacts } from "./compare.ts";
import { parseStreamsSpec } from "./replay.ts";
import { runBenchmark } from "./runner.ts";
import type { HarnessKind, SuiteKind } from "./types.ts";

const HELP_TEXT = `
@neargpu/bench — Agentic & SWE-bench Evaluation Runner

Usage:
  bun run bench [options]

Options:
  --suite <local-polyglot|swebench|session-replay>
                                      Benchmark suite (default: local-polyglot)
  --harness <agent-loop|opencode|pi|fx>
                                      Coding harness adapter (default: agent-loop)
  --model <id>                        Target gateway model ID (default: qwen-coder)
  --provider <id>                     Optional compute provider ID to target for this run
  --context-length <tokens>           Override model context window for external CLI harnesses
  --streams <n1,n2,...>               Concurrency tiers for --suite session-replay (default: 1,2,4)
  --session <path.json>               Optional recorded multi-turn session JSON for session-replay
  --gateway-url <url>                 Gateway base URL (default: http://127.0.0.1:8080)
  --control-plane-url <url>           Control plane URL (default: http://127.0.0.1:3001)
  --dataset <path>                    SWE-bench JSONL file path (required for --suite swebench)
  --limit <N>                         Evaluate at most N instances
  --instance <id1,id2>                Filter specific instance IDs (comma-separated)
  --docker-eval                       Grade SWE-bench patches inside prebuilt Docker containers
  --repo-cache-dir <dir>              Local cache directory of bare/cloned SWE-bench git repos
  --out-dir <dir>                     Output directory (default: .data/bench/<timestamp>)
  --api-key <ngpu_sk_...>             Optional existing API key (otherwise provisions a scoped key)
  --api-key-id <uuid>                 Optional API key UUID for usage filtering
  --token <bearer>                    Operator login that a run with --api-key reads the settings and the usage
                                      with (default: NGPU_TOKEN, then the login that \`ngpu login\` has stored)
  --timeout-sec <sec>                 Per-task timeout in seconds (default: 180)
  --max-turns <N>                     Max tool turns for agent-loop (default: 8)
  --baseline <scorecard.json>         Compare against a baseline scorecard and enforce promotion gate
  --candidate <scorecard.json>        Compare an existing candidate scorecard without running a new rollout
  --max-regression-pct <n>            Max allowed drop in % Resolved vs --baseline (default: 0)
  --help                              Show this help message
`.trim();

export async function runBenchCli(
  argv: string[] = Bun.argv.slice(2),
  env: Record<string, string | undefined> = process.env,
): Promise<number> {
  const { values } = parseArgs({
    args: argv,
    options: {
      suite: { type: "string", default: "local-polyglot" },
      harness: { type: "string", default: "agent-loop" },
      model: { type: "string", default: "qwen-coder" },
      provider: { type: "string" },
      "context-length": { type: "string" },
      streams: { type: "string" },
      session: { type: "string" },
      "gateway-url": { type: "string", default: "http://127.0.0.1:8080" },
      "control-plane-url": { type: "string", default: "http://127.0.0.1:3001" },
      dataset: { type: "string" },
      limit: { type: "string" },
      instance: { type: "string" },
      "docker-eval": { type: "boolean", default: false },
      "repo-cache-dir": { type: "string" },
      "out-dir": { type: "string" },
      "api-key": { type: "string" },
      "api-key-id": { type: "string" },
      token: { type: "string" },
      "timeout-sec": { type: "string", default: "180" },
      "max-turns": { type: "string", default: "8" },
      baseline: { type: "string" },
      candidate: { type: "string" },
      "max-regression-pct": { type: "string", default: "0" },
      help: { type: "boolean", default: false },
    },
    strict: true,
  });

  if (values.help) {
    console.log(HELP_TEXT);
    return 0;
  }

  const maxRegressionPct = Number(values["max-regression-pct"]);
  if (!Number.isFinite(maxRegressionPct) || maxRegressionPct < 0) {
    throw new Error("--max-regression-pct must be a non-negative number");
  }

  if (values.candidate) {
    if (!values.baseline) {
      throw new Error("--candidate requires --baseline <scorecard.json>");
    }
    const baselineSc = await loadScorecardFile(values.baseline);
    const candidateSc = await loadScorecardFile(values.candidate);
    const comp = compareScorecards(baselineSc, candidateSc, {
      maxRegressionPct,
    });
    if (values["out-dir"]) {
      await writeComparisonArtifacts(values["out-dir"], comp);
    }
    console.log(
      `[bench] Gate ${comp.passed ? "PASSED" : "FAILED"}: baseline=${comp.baselinePassRatePct.toFixed(2)}% -> candidate=${comp.candidatePassRatePct.toFixed(2)}% (delta=${comp.passRateDeltaPct >= 0 ? "+" : ""}${comp.passRateDeltaPct.toFixed(2)}%, ttftDelta=${comp.ttftDeltaMs}ms, regressed=${comp.regressedInstances.join(",") || "none"})`,
    );
    return comp.passed ? 0 : 1;
  }

  const suite = values.suite as SuiteKind;
  if (suite !== "local-polyglot" && suite !== "swebench" && suite !== "session-replay") {
    throw new Error(`Unsupported --suite '${values.suite}'`);
  }

  const harness = values.harness as HarnessKind;
  if (harness !== "agent-loop" && harness !== "opencode" && harness !== "pi" && harness !== "fx") {
    throw new Error(`Unsupported --harness '${values.harness}'`);
  }

  const limit = values.limit !== undefined ? Number(values.limit) : undefined;
  if (limit !== undefined && (!Number.isInteger(limit) || limit < 1)) {
    throw new Error("--limit must be a positive integer");
  }

  const contextLength =
    values["context-length"] !== undefined ? Number(values["context-length"]) : undefined;
  if (contextLength !== undefined && (!Number.isInteger(contextLength) || contextLength < 512)) {
    throw new Error("--context-length must be an integer >= 512");
  }

  const streams = values.streams !== undefined ? parseStreamsSpec(values.streams) : undefined;

  const instanceIds = values.instance
    ? values.instance
        .split(",")
        .map((s) => s.trim())
        .filter((s) => s.length > 0)
    : undefined;

  const outDir = values["out-dir"] ?? `.data/bench/run-${Date.now()}`;
  const timeoutMs = Number(values["timeout-sec"]) * 1000;
  const maxTurns = Number(values["max-turns"]);

  const providerId = values.provider?.trim() || undefined;
  // Only the login can come from `ngpu login`. The addresses can't, because a benchmark at another place than
  // the one on the command line could start machines that cost money.
  const { controlPlaneUrl, gatewayUrl, token, loginIsFor } = await loadConfig(undefined, env, {
    controlPlaneUrl: values["control-plane-url"],
    gatewayUrl: values["gateway-url"],
    token: values.token,
  });
  console.log(
    `[bench] Running suite=${suite} harness=${harness} model=${values.model}${providerId ? ` provider=${providerId}` : ""} -> ${outDir}`,
  );

  const output = await runBenchmark({
    suite,
    harness,
    modelId: values.model,
    providerId,
    gatewayUrl,
    controlPlaneUrl,
    token,
    loginIsFor,
    outputDir: outDir,
    apiKey: values["api-key"],
    apiKeyId: values["api-key-id"],
    datasetPath: values.dataset,
    sessionPath: values.session,
    streams,
    contextLength,
    limit,
    instanceIds,
    repoCacheDir: values["repo-cache-dir"],
    dockerEval: values["docker-eval"],
    timeoutMs,
    maxTurns,
  });

  const sc = output.scorecard;
  console.log(
    `[bench] Completed: ${sc.resolvedTasks}/${sc.totalTasks} resolved (${sc.passRatePct.toFixed(2)}%) | tokens=${sc.telemetry.totalTokens} (prompt=${sc.telemetry.promptTokens}, cached=${sc.telemetry.cachedTokens ?? 0}, completion=${sc.telemetry.completionTokens}) | avgTtft=${sc.telemetry.avgTtftMs}ms`,
  );
  console.log(`  predictions: ${output.predictionsPath}`);
  if (output.replayPath) {
    console.log(`  replay:      ${output.replayPath}`);
  }
  console.log(`  scorecard:   ${output.scorecardMdPath}`);

  if (values.baseline) {
    const baselineSc = await loadScorecardFile(values.baseline);
    const comp = compareScorecards(baselineSc, sc, { maxRegressionPct });
    const compFiles = await writeComparisonArtifacts(outDir, comp);
    console.log(
      `[bench] Gate ${comp.passed ? "PASSED" : "FAILED"}: baseline=${comp.baselinePassRatePct.toFixed(2)}% -> candidate=${comp.candidatePassRatePct.toFixed(2)}% (delta=${comp.passRateDeltaPct >= 0 ? "+" : ""}${comp.passRateDeltaPct.toFixed(2)}%, ttftDelta=${comp.ttftDeltaMs}ms, regressed=${comp.regressedInstances.join(",") || "none"})`,
    );
    console.log(`  comparison:  ${compFiles.comparisonMdPath}`);
    return comp.passed ? 0 : 1;
  }

  return 0;
}

if (import.meta.main) {
  const code = await runBenchCli();
  if (code !== 0) {
    process.exit(code);
  }
}
