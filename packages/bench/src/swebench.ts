import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { gradePolyglotPatch } from "./polyglot.ts";
import type {
  BenchTask,
  HarnessAdapter,
  HarnessRunOptions,
  SweBenchPrediction,
  TaskEvaluationResult,
} from "./types.ts";
import {
  captureUnifiedGitDiff,
  execCommand,
  materializeGitWorkspace,
} from "./workspace.ts";

export interface RawSweBenchRecord {
  instance_id: string;
  repo: string;
  base_commit: string;
  problem_statement: string;
  test_patch?: string;
  FAIL_TO_PASS?: string | string[];
  PASS_TO_PASS?: string | string[];
  image_name?: string;
  docker_image?: string;
  test_cmd?: string;
  language?: string;
  repo_source_path?: string;
}

export interface LoadSweBenchOptions {
  limit?: number;
  instanceIds?: string[];
  repoCacheDir?: string;
}

function parseTestList(field: string | string[] | undefined): string[] {
  if (!field) return [];
  if (Array.isArray(field)) {
    return field.map(String).filter((s) => s.length > 0);
  }
  const trimmed = field.trim();
  if (!trimmed) return [];
  if (trimmed.startsWith("[")) {
    try {
      const parsed = JSON.parse(trimmed) as unknown;
      if (Array.isArray(parsed)) {
        return parsed.map(String).filter((s) => s.length > 0);
      }
    } catch {
      // fall through to single entry
    }
  }
  return [trimmed];
}

function inferLanguage(raw: RawSweBenchRecord): BenchTask["language"] {
  const lang = raw.language?.toLowerCase();
  if (
    lang === "typescript" ||
    lang === "rust" ||
    lang === "python" ||
    lang === "go" ||
    lang === "cpp" ||
    lang === "java"
  ) {
    return lang;
  }
  if (lang === "javascript" || lang === "js" || lang === "ts")
    return "typescript";
  if (lang === "c++" || lang === "c") return "cpp";
  return "python";
}

export function parseSweBenchDatasetJsonl(
  rawJsonl: string,
  opts: LoadSweBenchOptions = {},
): BenchTask[] {
  const filterSet =
    opts.instanceIds && opts.instanceIds.length > 0
      ? new Set(opts.instanceIds)
      : null;

  const tasks: BenchTask[] = [];
  for (const rawLine of rawJsonl.split("\n")) {
    const line = rawLine.trim();
    if (!line) continue;
    const row = JSON.parse(line) as RawSweBenchRecord;
    if (!row.instance_id || !row.problem_statement) {
      throw new Error(
        "Invalid SWE-bench JSONL row: missing instance_id or problem_statement",
      );
    }
    if (filterSet && !filterSet.has(row.instance_id)) {
      continue;
    }

    const repoSourcePath =
      row.repo_source_path ??
      (opts.repoCacheDir
        ? join(opts.repoCacheDir, row.repo.replace(/\//g, "__"))
        : `https://github.com/${row.repo}.git`);

    tasks.push({
      instanceId: row.instance_id,
      language: inferLanguage(row),
      problemStatement: row.problem_statement,
      repo: row.repo,
      repoSourcePath,
      baseCommit: row.base_commit,
      testPatch: row.test_patch,
      failToPass: parseTestList(row.FAIL_TO_PASS),
      passToPass: parseTestList(row.PASS_TO_PASS),
      dockerImage: row.docker_image ?? row.image_name,
      dockerTestCmd: row.test_cmd,
    });

    if (opts.limit !== undefined && tasks.length >= opts.limit) {
      break;
    }
  }
  return tasks;
}

export async function loadSweBenchDatasetFromFile(
  datasetPath: string,
  opts: LoadSweBenchOptions = {},
): Promise<BenchTask[]> {
  const raw = await readFile(datasetPath, "utf8");
  return parseSweBenchDatasetJsonl(raw, opts);
}

export function formatPredictionsJsonl(
  predictions: SweBenchPrediction[],
): string {
  if (predictions.length === 0) return "";
  return `${predictions.map((p) => JSON.stringify(p)).join("\n")}\n`;
}

export async function writePredictionsJsonl(
  outputPath: string,
  predictions: SweBenchPrediction[],
): Promise<void> {
  await writeFile(outputPath, formatPredictionsJsonl(predictions), "utf8");
}

export function deriveSweBenchDockerImage(
  task: BenchTask,
  archOverride?: "arm64" | "x86_64",
): string {
  if (task.dockerImage) return task.dockerImage;
  const arch = archOverride ?? (process.arch === "arm64" ? "arm64" : "x86_64");
  return `sweb.eval.${arch}.${task.instanceId.toLowerCase()}:latest`;
}

export interface DockerEvalOptions {
  dockerBin?: string;
  timeoutMs?: number;
  arch?: "arm64" | "x86_64";
}

function checkTestMarkersInOutput(
  output: string,
  failToPass: string[],
  passToPass: string[],
): boolean {
  const allRequired = [...failToPass, ...passToPass];
  for (const testName of allRequired) {
    // Reject explicit failure markers matching a required test identifier
    if (
      output.includes(`FAILED ${testName}`) ||
      output.includes(`${testName} FAILED`) ||
      output.includes(`test ${testName} ... FAILED`)
    ) {
      return false;
    }
  }
  return true;
}

export async function gradeSweBenchWithDocker(
  task: BenchTask,
  modelPatch: string,
  durationMs: number,
  turns: number,
  opts: DockerEvalOptions = {},
): Promise<TaskEvaluationResult> {
  if (!modelPatch.trim()) {
    return {
      instanceId: task.instanceId,
      language: task.language,
      status: "empty_patch",
      resolved: false,
      modelPatch: "",
      durationMs,
      turns,
      graderOutput: "No git diff produced by harness",
    };
  }

  const patchDir = await mkdtemp(
    join(tmpdir(), `neargpu-sweb-patch-${task.instanceId}-`),
  );
  try {
    const normalizedModelPatch = modelPatch.endsWith("\n")
      ? modelPatch
      : `${modelPatch}\n`;
    await writeFile(
      join(patchDir, "model.patch"),
      normalizedModelPatch,
      "utf8",
    );

    const hasTestPatch = Boolean(
      task.testPatch && task.testPatch.trim().length > 0,
    );
    if (hasTestPatch && task.testPatch) {
      const normalizedTestPatch = task.testPatch.endsWith("\n")
        ? task.testPatch
        : `${task.testPatch}\n`;
      await writeFile(
        join(patchDir, "test.patch"),
        normalizedTestPatch,
        "utf8",
      );
    }

    const image = deriveSweBenchDockerImage(task, opts.arch);
    const dockerBin = opts.dockerBin ?? "docker";
    const testCmd =
      task.dockerTestCmd ??
      (task.failToPass && task.failToPass.length > 0
        ? `pytest -q ${[...task.failToPass, ...(task.passToPass ?? [])].map((t) => JSON.stringify(t)).join(" ")}`
        : "/bin/sh -lc 'if [ -x /eval.sh ]; then /eval.sh; else pytest -q; fi'");

    const containerScript = [
      "set -e",
      "git apply --whitespace=nowarn /bench_patches/model.patch || exit 42",
      hasTestPatch
        ? "git apply --whitespace=nowarn /bench_patches/test.patch || exit 42"
        : "true",
      testCmd,
    ].join(" && ");

    const runRes = await execCommand(
      [
        dockerBin,
        "run",
        "--rm",
        "--network",
        "none",
        "-v",
        `${patchDir}:/bench_patches:ro`,
        image,
        "/bin/sh",
        "-lc",
        containerScript,
      ],
      {
        cwd: patchDir,
        timeoutMs: opts.timeoutMs ?? 300_000,
      },
    );

    const combinedOutput = `${runRes.stdout}\n${runRes.stderr}`.trim();
    if (runRes.timedOut) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "timeout",
        resolved: false,
        modelPatch,
        durationMs,
        turns,
        graderOutput: `Docker evaluation timed out:\n${combinedOutput}`,
      };
    }

    if (runRes.exitCode === 42) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "apply_failed",
        resolved: false,
        modelPatch,
        durationMs,
        turns,
        graderOutput:
          combinedOutput || "git apply failed inside evaluation container",
      };
    }

    const markersPass = checkTestMarkersInOutput(
      combinedOutput,
      task.failToPass ?? [],
      task.passToPass ?? [],
    );
    const resolved = runRes.exitCode === 0 && markersPass;

    return {
      instanceId: task.instanceId,
      language: task.language,
      status: resolved ? "resolved" : "test_failed",
      resolved,
      modelPatch,
      durationMs,
      turns,
      graderOutput: combinedOutput,
    };
  } finally {
    await rm(patchDir, { recursive: true, force: true });
  }
}

export async function evaluateSweBenchTask(
  task: BenchTask,
  harness: HarnessAdapter,
  options: Omit<HarnessRunOptions, "workdir" | "problemStatement">,
  evalOpts: { dockerEval?: boolean; dockerOptions?: DockerEvalOptions } = {},
): Promise<TaskEvaluationResult> {
  const started = performance.now();
  const ws = await materializeGitWorkspace(task);
  try {
    const runRes = await harness.run({
      ...options,
      workdir: ws.workdir,
      problemStatement: task.problemStatement,
    });
    const durationMs = Math.round(performance.now() - started);
    const modelPatch = await captureUnifiedGitDiff(ws.workdir, ws.baseCommit);

    if (runRes.timedOut) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "timeout",
        resolved: false,
        modelPatch,
        durationMs,
        turns: runRes.turns,
        graderOutput: runRes.error ?? "Harness execution timed out",
      };
    }

    if (!runRes.ok && !modelPatch.trim()) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "harness_error",
        resolved: false,
        modelPatch: "",
        durationMs,
        turns: runRes.turns,
        graderOutput:
          `${runRes.error ?? "Harness failed"}\n${runRes.logs}`.trim(),
      };
    }

    if (!modelPatch.trim()) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "empty_patch",
        resolved: false,
        modelPatch: "",
        durationMs,
        turns: runRes.turns,
        graderOutput: "No git diff produced by harness",
      };
    }

    if (evalOpts.dockerEval) {
      return await gradeSweBenchWithDocker(
        task,
        modelPatch,
        durationMs,
        runRes.turns,
        evalOpts.dockerOptions,
      );
    }

    if (task.testCommand) {
      return await gradePolyglotPatch(
        task,
        modelPatch,
        durationMs,
        runRes.turns,
      );
    }

    return {
      instanceId: task.instanceId,
      language: task.language,
      status: "test_failed",
      resolved: false,
      modelPatch,
      durationMs,
      turns: runRes.turns,
      graderOutput:
        "Prediction patch captured; container verification skipped (enable --docker-eval to grade FAIL_TO_PASS / PASS_TO_PASS)",
    };
  } finally {
    await ws.cleanup();
  }
}
