export type HarnessKind = "agent-loop" | "opencode" | "pi" | "fx";

export type SuiteKind = "local-polyglot" | "swebench";

export type FailureCategory =
  "empty_patch" | "apply_failed" | "test_failed" | "timeout" | "harness_error";

export type TaskOutcomeStatus = "resolved" | FailureCategory;

export interface BenchTask {
  instanceId: string;
  language: "typescript" | "rust" | "python" | "go" | "cpp" | "java" | "other";
  problemStatement: string;
  /** Inline files used by self-contained offline suites (`local-polyglot`). */
  workspaceFiles?: Record<string, string>;
  /** Holdout verification files injected only into a clean grading workspace. */
  verificationFiles?: Record<string, string>;
  /** Command run inside the clean grading workspace to verify the applied patch. */
  testCommand?: string[];
  /** Git repository path or URL for `swebench` tasks. */
  repo?: string;
  repoSourcePath?: string;
  baseCommit?: string;
  testPatch?: string;
  failToPass?: string[];
  passToPass?: string[];
  dockerImage?: string;
  dockerTestCmd?: string;
}

export interface HarnessRunOptions {
  workdir: string;
  gatewayUrl: string;
  apiKey: string;
  modelId: string;
  problemStatement: string;
  timeoutMs: number;
  maxTurns?: number;
  binaryOverride?: string;
}

export interface HarnessRunResult {
  ok: boolean;
  timedOut: boolean;
  turns: number;
  error?: string;
  logs: string;
}

export interface HarnessAdapter {
  readonly kind: HarnessKind;
  run(opts: HarnessRunOptions): Promise<HarnessRunResult>;
}

export interface TaskEvaluationResult {
  instanceId: string;
  language: BenchTask["language"];
  status: TaskOutcomeStatus;
  resolved: boolean;
  modelPatch: string;
  durationMs: number;
  turns: number;
  graderOutput: string;
}

export interface SweBenchPrediction {
  instance_id: string;
  model_name_or_path: string;
  model_patch: string;
}

export interface TelemetrySummary {
  eventsCount: number;
  promptTokens: number;
  completionTokens: number;
  totalTokens: number;
  avgTtftMs: number;
  maxColdStartMs: number;
  totalGatewayLatencyMs: number;
}

export interface BenchmarkScorecard {
  runId: string;
  suite: SuiteKind;
  harness: HarnessKind;
  modelId: string;
  providerId?: string;
  gatewayUrl: string;
  startedAt: string;
  completedAt: string;
  totalTasks: number;
  resolvedTasks: number;
  passRatePct: number;
  failureTaxonomy: Record<FailureCategory, number>;
  telemetry: TelemetrySummary;
  results: TaskEvaluationResult[];
}
