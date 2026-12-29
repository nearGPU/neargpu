export type HarnessKind = "agent-loop" | "opencode" | "pi" | "fx";

export type SuiteKind = "local-polyglot" | "swebench" | "session-replay";

export type FailureCategory =
  "empty_patch" | "apply_failed" | "test_failed" | "timeout" | "harness_error";

export type TaskOutcomeStatus = "resolved" | FailureCategory;

export interface CatalogEngineConfigSnapshot {
  contextLength: number;
  toolCallGrammar?: boolean;
  cacheReuseTokens?: number;
  speculativeDecoding?: Record<string, unknown>;
  extraArgs?: string[];
}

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
  contextLength?: number;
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

export interface SessionReplayMessage {
  role: "system" | "user" | "assistant" | "tool";
  content?: string | null;
  tool_calls?: unknown[];
  tool_call_id?: string;
}

export interface SessionReplayFixture {
  id: string;
  description?: string;
  system?: string;
  tools?: unknown[];
  /** Each entry is the user/tool message(s) appended on that turn onto the growing conversation history. */
  turns: SessionReplayMessage[][];
}

export interface SessionReplayTierSummary {
  streams: number;
  turnsPerStream: number;
  totalRequests: number;
  completedRequests: number;
  failedRequests: number;
  wallClockMs: number;
  coldTtftMs: number;
  avgTtftMs: number;
  avgWarmTtftMs: number;
  p50WarmTtftMs: number;
  promptTokens: number;
  completionTokens: number;
  cachedTokens: number;
  cacheHitPct: number;
  avgPromptTokPerSec: number;
  avgGenerationTokPerSec: number;
  clusterGenerationTokPerSec: number;
}

export interface SessionReplayReport {
  fixtureId: string;
  modelId: string;
  providerId?: string;
  engine?: string;
  engineVersion?: string;
  tiers: SessionReplayTierSummary[];
}

export interface TelemetrySummary {
  eventsCount: number;
  promptTokens: number;
  completionTokens: number;
  totalTokens: number;
  cachedTokens?: number;
  cacheHitPct?: number;
  avgTtftMs: number;
  avgWarmTtftMs?: number;
  maxColdStartMs: number;
  totalGatewayLatencyMs: number;
  avgPromptTokPerSec?: number;
  avgGenerationTokPerSec?: number;
  engine?: string;
  engineVersion?: string;
}

export interface BenchmarkScorecard {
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
  totalTasks: number;
  resolvedTasks: number;
  passRatePct: number;
  failureTaxonomy: Record<FailureCategory, number>;
  telemetry: TelemetrySummary;
  sessionReplay?: SessionReplayReport;
  results: TaskEvaluationResult[];
}
