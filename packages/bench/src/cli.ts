import { parseArgs } from "node:util";
import { runBenchmark } from "./runner.ts";
import type { HarnessKind, SuiteKind } from "./types.ts";

const HELP_TEXT = `
@neargpu/bench — Agentic & SWE-bench Evaluation Runner

Usage:
  bun run bench [options]

Options:
  --suite <local-polyglot|swebench>   Benchmark suite (default: local-polyglot)
  --harness <agent-loop|opencode|pi|fx>
                                      Coding harness adapter (default: agent-loop)
  --model <id>                        Target gateway model ID (default: qwen-coder)
  --gateway-url <url>                 Gateway base URL (default: http://127.0.0.1:8080)
  --control-plane-url <url>           Control plane URL (default: http://127.0.0.1:3001)
  --dataset <path>                    SWE-bench JSONL file path (required for --suite swebench)
  --limit <N>                         Evaluate at most N instances
  --instance <id1,id2>                Filter specific instance IDs (comma-separated)
  --docker-eval                       Grade SWE-bench patches inside prebuilt Docker containers
  --repo-cache-dir <dir>              Local cache directory of bare/cloned SWE-bench git repos
  --out-dir <dir>                     Output directory (default: .data/bench/<timestamp>)
  --api-key <ngpu_sk_...>              Optional existing API key (otherwise provisions a scoped key)
  --api-key-id <uuid>                 Optional API key UUID for usage filtering
  --timeout-sec <sec>                 Per-task timeout in seconds (default: 180)
  --max-turns <N>                     Max tool turns for agent-loop (default: 8)
  --help                              Show this help message
`.trim();

async function main() {
  const { values } = parseArgs({
    args: Bun.argv.slice(2),
    options: {
      suite: { type: "string", default: "local-polyglot" },
      harness: { type: "string", default: "agent-loop" },
      model: { type: "string", default: "qwen-coder" },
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
      "timeout-sec": { type: "string", default: "180" },
      "max-turns": { type: "string", default: "8" },
      help: { type: "boolean", default: false },
    },
    strict: true,
  });

  if (values.help) {
    console.log(HELP_TEXT);
    return;
  }

  const suite = values.suite as SuiteKind;
  if (suite !== "local-polyglot" && suite !== "swebench") {
    throw new Error(`Unsupported --suite '${values.suite}'`);
  }

  const harness = values.harness as HarnessKind;
  if (
    harness !== "agent-loop" &&
    harness !== "opencode" &&
    harness !== "pi" &&
    harness !== "fx"
  ) {
    throw new Error(`Unsupported --harness '${values.harness}'`);
  }

  const limit = values.limit !== undefined ? Number(values.limit) : undefined;
  if (limit !== undefined && (!Number.isInteger(limit) || limit < 1)) {
    throw new Error("--limit must be a positive integer");
  }

  const instanceIds = values.instance
    ? values.instance
        .split(",")
        .map((s) => s.trim())
        .filter((s) => s.length > 0)
    : undefined;

  const outDir = values["out-dir"] ?? `.data/bench/run-${Date.now()}`;
  const timeoutMs = Number(values["timeout-sec"]) * 1000;
  const maxTurns = Number(values["max-turns"]);

  console.log(
    `[bench] Running suite=${suite} harness=${harness} model=${values.model} -> ${outDir}`,
  );

  const output = await runBenchmark({
    suite,
    harness,
    modelId: values.model,
    gatewayUrl: values["gateway-url"],
    controlPlaneUrl: values["control-plane-url"],
    outputDir: outDir,
    apiKey: values["api-key"],
    apiKeyId: values["api-key-id"],
    datasetPath: values.dataset,
    limit,
    instanceIds,
    repoCacheDir: values["repo-cache-dir"],
    dockerEval: values["docker-eval"],
    timeoutMs,
    maxTurns,
  });

  const sc = output.scorecard;
  console.log(
    `[bench] Completed: ${sc.resolvedTasks}/${sc.totalTasks} resolved (${sc.passRatePct.toFixed(2)}%) | tokens=${sc.telemetry.totalTokens} (prompt=${sc.telemetry.promptTokens}, completion=${sc.telemetry.completionTokens}) | avgTtft=${sc.telemetry.avgTtftMs}ms`,
  );
  console.log(`  predictions: ${output.predictionsPath}`);
  console.log(`  scorecard:   ${output.scorecardMdPath}`);
}

if (import.meta.main) {
  await main();
}
