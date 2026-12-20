import { createHarnessAdapter } from "./harnesses.ts";
import { evaluatePolyglotTask, LOCAL_POLYGLOT_TASKS } from "./polyglot.ts";
import {
  buildBenchmarkScorecard,
  fetchControlPlaneTelemetry,
  provisionScopedBenchmarkKey,
  writeBenchmarkArtifacts,
} from "./scorecard.ts";
import {
  type DockerEvalOptions,
  evaluateSweBenchTask,
  loadSweBenchDatasetFromFile,
} from "./swebench.ts";
import type {
  BenchmarkScorecard,
  BenchTask,
  HarnessKind,
  SuiteKind,
  SweBenchPrediction,
  TaskEvaluationResult,
} from "./types.ts";

export interface RunBenchmarkOptions {
  suite: SuiteKind;
  harness: HarnessKind;
  modelId: string;
  gatewayUrl: string;
  controlPlaneUrl: string;
  outputDir: string;
  apiKey?: string;
  apiKeyId?: string;
  datasetPath?: string;
  tasksOverride?: BenchTask[];
  limit?: number;
  instanceIds?: string[];
  repoCacheDir?: string;
  dockerEval?: boolean;
  dockerOptions?: DockerEvalOptions;
  timeoutMs?: number;
  maxTurns?: number;
  binaryOverride?: string;
  usageFlushDelayMs?: number;
}

export interface RunBenchmarkOutput {
  scorecard: BenchmarkScorecard;
  predictions: SweBenchPrediction[];
  predictionsPath: string;
  scorecardJsonPath: string;
  scorecardMdPath: string;
}

export async function runBenchmark(
  opts: RunBenchmarkOptions,
): Promise<RunBenchmarkOutput> {
  const runId = `${Date.now()}-${crypto.randomUUID().slice(0, 8)}`;
  const startedAt = new Date().toISOString();

  let apiKey = opts.apiKey;
  let apiKeyId = opts.apiKeyId;
  if (!apiKey) {
    const provisioned = await provisionScopedBenchmarkKey(
      opts.controlPlaneUrl,
      opts.modelId,
      runId,
    );
    apiKey = provisioned.apiKey;
    apiKeyId = provisioned.apiKeyId;
  }

  let tasks: BenchTask[];
  if (opts.tasksOverride) {
    tasks = opts.tasksOverride;
  } else if (opts.suite === "local-polyglot") {
    const filtered =
      opts.instanceIds && opts.instanceIds.length > 0
        ? LOCAL_POLYGLOT_TASKS.filter((t) =>
            opts.instanceIds!.includes(t.instanceId),
          )
        : LOCAL_POLYGLOT_TASKS;
    tasks = opts.limit !== undefined ? filtered.slice(0, opts.limit) : filtered;
  } else {
    if (!opts.datasetPath) {
      throw new Error(
        "--dataset <path.jsonl> is required when --suite swebench is selected",
      );
    }
    tasks = await loadSweBenchDatasetFromFile(opts.datasetPath, {
      limit: opts.limit,
      instanceIds: opts.instanceIds,
      repoCacheDir: opts.repoCacheDir,
    });
  }

  const adapter = createHarnessAdapter(opts.harness);
  const results: TaskEvaluationResult[] = [];
  const predictions: SweBenchPrediction[] = [];

  for (const task of tasks) {
    const res =
      opts.suite === "swebench"
        ? await evaluateSweBenchTask(
            task,
            adapter,
            {
              gatewayUrl: opts.gatewayUrl,
              apiKey,
              modelId: opts.modelId,
              timeoutMs: opts.timeoutMs ?? 180_000,
              maxTurns: opts.maxTurns,
              binaryOverride: opts.binaryOverride,
            },
            {
              dockerEval: opts.dockerEval,
              dockerOptions: opts.dockerOptions,
            },
          )
        : await evaluatePolyglotTask(task, adapter, {
            gatewayUrl: opts.gatewayUrl,
            apiKey,
            modelId: opts.modelId,
            timeoutMs: opts.timeoutMs ?? 120_000,
            maxTurns: opts.maxTurns,
            binaryOverride: opts.binaryOverride,
          });

    results.push(res);
    predictions.push({
      instance_id: task.instanceId,
      model_name_or_path: `${opts.harness}/${opts.modelId}`,
      model_patch: res.modelPatch,
    });
  }

  // Allow asynchronous fire-and-forget Gateway -> Control Plane `/internal/usage` writes to settle
  await Bun.sleep(opts.usageFlushDelayMs ?? 150);

  const telemetry = await fetchControlPlaneTelemetry(opts.controlPlaneUrl, {
    apiKeyId,
    modelId: apiKeyId ? undefined : opts.modelId,
    limit: 1000,
  });

  const completedAt = new Date().toISOString();
  const scorecard = buildBenchmarkScorecard({
    runId,
    suite: opts.suite,
    harness: opts.harness,
    modelId: opts.modelId,
    gatewayUrl: opts.gatewayUrl,
    startedAt,
    completedAt,
    results,
    telemetry,
  });

  const paths = await writeBenchmarkArtifacts(
    opts.outputDir,
    scorecard,
    predictions,
  );
  return {
    scorecard,
    predictions,
    ...paths,
  };
}
