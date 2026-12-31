import type { CatalogAccess } from "../../cli/src/config.ts";
import { createHarnessAdapter, DEFAULT_HARNESS_CONTEXT_LENGTH } from "./harnesses.ts";
import { evaluatePolyglotTask, LOCAL_POLYGLOT_TASKS } from "./polyglot.ts";
import {
  DEFAULT_SESSION_REPLAY_STREAMS,
  loadSessionReplayFixture,
  runSessionReplaySuite,
  writeSessionReplayArtifact,
} from "./replay.ts";
import {
  buildBenchmarkScorecard,
  fetchCatalogModelMetadata,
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
  SessionReplayFixture,
  SessionReplayReport,
  SuiteKind,
  SweBenchPrediction,
  TaskEvaluationResult,
} from "./types.ts";

/** The login in here reads the model's settings and the usage of a run with its own `apiKey`. */
export interface RunBenchmarkOptions extends CatalogAccess {
  suite: SuiteKind;
  harness: HarnessKind;
  modelId: string;
  providerId?: string;
  gatewayUrl: string;
  outputDir: string;
  apiKey?: string;
  apiKeyId?: string;
  datasetPath?: string;
  sessionPath?: string;
  sessionFixtureOverride?: SessionReplayFixture;
  streams?: number[];
  contextLength?: number;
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
  replayPath?: string;
}

function splitModelAndProvider(
  rawModelId: string,
  explicitProviderId?: string,
): { baseModelId: string; providerId?: string } {
  const trimmedModel = rawModelId.trim();
  const trimmedProv = explicitProviderId?.trim() || undefined;
  const atIdx = trimmedModel.indexOf("@");
  if (atIdx > 0 && atIdx < trimmedModel.length - 1) {
    const base = trimmedModel.slice(0, atIdx).trim();
    const inlineProv = trimmedModel.slice(atIdx + 1).trim();
    return {
      baseModelId: base,
      providerId: trimmedProv ?? (inlineProv || undefined),
    };
  }
  return {
    baseModelId: trimmedModel,
    providerId: trimmedProv,
  };
}

export async function runBenchmark(opts: RunBenchmarkOptions): Promise<RunBenchmarkOutput> {
  const runId = `${Date.now()}-${crypto.randomUUID().slice(0, 8)}`;
  const startedAt = new Date().toISOString();
  const { baseModelId, providerId } = splitModelAndProvider(opts.modelId, opts.providerId);

  let apiKey = opts.apiKey;
  let apiKeyId = opts.apiKeyId;
  let access: CatalogAccess = {
    controlPlaneUrl: opts.controlPlaneUrl.replace(/\/+$/, ""),
    token: opts.token,
    loginIsFor: opts.loginIsFor,
  };
  let harnessModelId = baseModelId;
  if (!apiKey) {
    const provisioned = await provisionScopedBenchmarkKey(
      access.controlPlaneUrl,
      baseModelId,
      runId,
      providerId,
    );
    apiKey = provisioned.apiKey;
    apiKeyId = provisioned.apiKeyId;
    access = { controlPlaneUrl: access.controlPlaneUrl, token: provisioned.token };
  } else if (providerId) {
    // When using a caller-supplied API key alongside `--provider`, qualify `model@provider`
    // so both built-in and external CLI harnesses target the chosen backend without needing a new key.
    harnessModelId = `${baseModelId}@${providerId}`;
  }

  // The usage is only read after the last task, which can be hours away. So this reads a line of it as well,
  // and a run without a valid login ends here.
  const usageOfThisRun = { apiKeyId, modelId: apiKeyId ? undefined : baseModelId };
  const catalogMeta = await fetchCatalogModelMetadata(access, baseModelId);
  await fetchControlPlaneTelemetry(access, { ...usageOfThisRun, limit: 1 });
  const effectiveContextLength =
    opts.contextLength ??
    catalogMeta?.engineConfig?.contextLength ??
    DEFAULT_HARNESS_CONTEXT_LENGTH;

  const results: TaskEvaluationResult[] = [];
  const predictions: SweBenchPrediction[] = [];
  let sessionReplayReport: SessionReplayReport | undefined;
  let replayPath: string | undefined;

  if (opts.suite === "session-replay") {
    const fixture =
      opts.sessionFixtureOverride ?? (await loadSessionReplayFixture(opts.sessionPath));
    const streamTiers =
      opts.streams && opts.streams.length > 0 ? opts.streams : [...DEFAULT_SESSION_REPLAY_STREAMS];
    const replayOut = await runSessionReplaySuite({
      fixture,
      streamTiers,
      gatewayUrl: opts.gatewayUrl,
      apiKey,
      harnessModelId,
      baseModelId,
      providerId,
      engine: catalogMeta?.engine,
      timeoutMs: opts.timeoutMs ?? 180_000,
    });
    sessionReplayReport = replayOut.report;
    results.push(...replayOut.results);
  } else {
    let tasks: BenchTask[];
    if (opts.tasksOverride) {
      tasks = opts.tasksOverride;
    } else if (opts.suite === "local-polyglot") {
      const filtered =
        opts.instanceIds && opts.instanceIds.length > 0
          ? LOCAL_POLYGLOT_TASKS.filter((t) => opts.instanceIds!.includes(t.instanceId))
          : LOCAL_POLYGLOT_TASKS;
      tasks = opts.limit !== undefined ? filtered.slice(0, opts.limit) : filtered;
    } else {
      if (!opts.datasetPath) {
        throw new Error("--dataset <path.jsonl> is required when --suite swebench is selected");
      }
      tasks = await loadSweBenchDatasetFromFile(opts.datasetPath, {
        limit: opts.limit,
        instanceIds: opts.instanceIds,
        repoCacheDir: opts.repoCacheDir,
      });
    }

    const adapter = createHarnessAdapter(opts.harness);

    for (const task of tasks) {
      const res =
        opts.suite === "swebench"
          ? await evaluateSweBenchTask(
              task,
              adapter,
              {
                gatewayUrl: opts.gatewayUrl,
                apiKey,
                modelId: harnessModelId,
                timeoutMs: opts.timeoutMs ?? 180_000,
                maxTurns: opts.maxTurns,
                contextLength: effectiveContextLength,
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
              modelId: harnessModelId,
              timeoutMs: opts.timeoutMs ?? 120_000,
              maxTurns: opts.maxTurns,
              contextLength: effectiveContextLength,
              binaryOverride: opts.binaryOverride,
            });

      results.push(res);
      predictions.push({
        instance_id: task.instanceId,
        model_name_or_path: providerId
          ? `${opts.harness}/${baseModelId}@${providerId}`
          : `${opts.harness}/${baseModelId}`,
        model_patch: res.modelPatch,
      });
    }
  }

  // Allow asynchronous fire-and-forget Gateway -> Control Plane `/internal/usage` writes to settle
  await Bun.sleep(opts.usageFlushDelayMs ?? 150);

  const telemetry = await fetchControlPlaneTelemetry(access, { ...usageOfThisRun, limit: 1000 });

  if (sessionReplayReport) {
    const resolvedEngine = sessionReplayReport.engine ?? telemetry.engine;
    if (resolvedEngine) sessionReplayReport.engine = resolvedEngine;
    if (telemetry.engineVersion) sessionReplayReport.engineVersion = telemetry.engineVersion;
    replayPath = await writeSessionReplayArtifact(opts.outputDir, sessionReplayReport);
  }

  const completedAt = new Date().toISOString();
  const scorecard = buildBenchmarkScorecard({
    runId,
    suite: opts.suite,
    harness: opts.harness,
    modelId: baseModelId,
    providerId,
    engine: catalogMeta?.engine,
    engineConfig: opts.contextLength
      ? { ...catalogMeta?.engineConfig, contextLength: effectiveContextLength }
      : catalogMeta?.engineConfig,
    gatewayUrl: opts.gatewayUrl,
    startedAt,
    completedAt,
    results,
    telemetry,
    sessionReplay: sessionReplayReport,
  });

  const paths = await writeBenchmarkArtifacts(opts.outputDir, scorecard, predictions);
  return {
    scorecard,
    predictions,
    ...paths,
    ...(replayPath ? { replayPath } : {}),
  };
}
