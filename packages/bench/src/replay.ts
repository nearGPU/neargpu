import { mkdir, readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type {
  SessionReplayFixture,
  SessionReplayMessage,
  SessionReplayReport,
  SessionReplayTierSummary,
  TaskEvaluationResult,
} from "./types.ts";

export const DEFAULT_SESSION_REPLAY_STREAMS = [1, 2, 4] as const;

export const DEFAULT_CODING_SESSION_FIXTURE: SessionReplayFixture = {
  id: "builtin-coding-agent-3turn",
  description:
    "Three-turn coding agent conversation with tool schemas and progressive repository context exercising prefix KV-cache reuse across concurrent streams.",
  system:
    "You are an autonomous systems engineering agent working in a TypeScript and Rust monorepo. Prefer minimal, surgical edits and concise technical explanations.",
  tools: [
    {
      type: "function",
      function: {
        name: "read_file",
        description: "Read UTF-8 file contents from the workspace.",
        parameters: {
          type: "object",
          properties: {
            path: { type: "string", description: "Relative file path" },
          },
          required: ["path"],
        },
      },
    },
    {
      type: "function",
      function: {
        name: "edit_file",
        description: "Replace an exact target snippet in a file.",
        parameters: {
          type: "object",
          properties: {
            path: { type: "string" },
            target: { type: "string" },
            replacement: { type: "string" },
          },
          required: ["path", "target", "replacement"],
        },
      },
    },
  ],
  turns: [
    [
      {
        role: "user",
        content:
          "Inspect `src/ttl_cache.ts` (`get` checks `nowMs > entry.expiresAt` instead of `>=` and never refreshes Map insertion order on hit). Summarize both bugs in two bullet points without calling tools.",
      },
    ],
    [
      {
        role: "user",
        content:
          "Now draft the corrected `get(key: K, nowMs: number)` method in TypeScript in a single fenced code block.",
      },
    ],
    [
      {
        role: "user",
        content:
          "Finally, list two edge-case unit tests (`expiresAt === nowMs` boundary and overwrite-without-eviction in `set`) in three concise lines.",
      },
    ],
  ],
};

export function parseStreamsSpec(raw?: string): number[] {
  if (!raw || raw.trim().length === 0) {
    return [...DEFAULT_SESSION_REPLAY_STREAMS];
  }
  const seen = new Set<number>();
  const out: number[] = [];
  for (const part of raw.split(",")) {
    const trimmed = part.trim();
    if (!trimmed) continue;
    const n = Number(trimmed);
    if (!Number.isInteger(n) || n < 1 || n > 128) {
      throw new Error(`Invalid --streams tier '${trimmed}': expected integers between 1 and 128`);
    }
    if (!seen.has(n)) {
      seen.add(n);
      out.push(n);
    }
  }
  if (out.length === 0) {
    throw new Error("--streams must specify at least one positive integer");
  }
  return out;
}

export async function loadSessionReplayFixture(path?: string): Promise<SessionReplayFixture> {
  if (!path) {
    return DEFAULT_CODING_SESSION_FIXTURE;
  }
  const raw = await readFile(path, "utf8");
  const parsed = JSON.parse(raw) as Record<string, unknown>;
  if (!parsed || typeof parsed !== "object") {
    throw new Error(`Invalid session replay JSON at '${path}'`);
  }

  const id =
    typeof parsed.id === "string" && parsed.id.trim().length > 0
      ? parsed.id.trim()
      : "custom-session";
  const system = typeof parsed.system === "string" ? parsed.system : undefined;
  const tools = Array.isArray(parsed.tools) ? parsed.tools : undefined;

  if (Array.isArray(parsed.turns) && parsed.turns.length > 0) {
    const turns: SessionReplayMessage[][] = parsed.turns.map((turn, idx) => {
      if (Array.isArray(turn)) {
        return turn as SessionReplayMessage[];
      }
      if (turn && typeof turn === "object" && "role" in turn) {
        return [turn as SessionReplayMessage];
      }
      if (
        turn &&
        typeof turn === "object" &&
        Array.isArray((turn as { messages?: unknown }).messages)
      ) {
        return (turn as { messages: SessionReplayMessage[] }).messages;
      }
      throw new Error(`Invalid turn at index ${idx} in '${path}'`);
    });
    return { id, system, tools, turns };
  }

  if (Array.isArray(parsed.messages) && parsed.messages.length > 0) {
    const msgs = parsed.messages as SessionReplayMessage[];
    let extractedSystem = system;
    const turns: SessionReplayMessage[][] = [];
    let currentBatch: SessionReplayMessage[] = [];

    for (const m of msgs) {
      if (m.role === "system" && !extractedSystem && typeof m.content === "string") {
        extractedSystem = m.content;
        continue;
      }
      if (m.role === "assistant") {
        if (currentBatch.length > 0) {
          turns.push(currentBatch);
          currentBatch = [];
        }
        continue;
      }
      currentBatch.push(m);
    }
    if (currentBatch.length > 0) {
      turns.push(currentBatch);
    }
    if (turns.length === 0) {
      throw new Error(`Session fixture '${path}' contained no replayable user/tool turns`);
    }
    return { id, system: extractedSystem, tools, turns };
  }

  throw new Error(
    `Session fixture '${path}' must contain a non-empty 'turns' array or 'messages' transcript`,
  );
}

interface SingleTurnMetrics {
  ok: boolean;
  error?: string;
  assistantReply: string;
  sawColdKeepalive: boolean;
  ttftMs: number;
  durationMs: number;
  promptTokens: number;
  completionTokens: number;
  cachedTokens: number;
  promptTokPerSec: number;
  generationTokPerSec: number;
}

async function executeStreamedReplayTurn(params: {
  gatewayUrl: string;
  apiKey: string;
  modelId: string;
  messages: SessionReplayMessage[];
  tools?: unknown[];
  timeoutMs: number;
}): Promise<SingleTurnMetrics> {
  const baseUrl = params.gatewayUrl.replace(/\/+$/, "");
  const started = performance.now();
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), params.timeoutMs);

  let sawColdKeepalive = false;
  let firstDeltaMs: number | null = null;
  let promptTokens = 0;
  let completionTokens = 0;
  let cachedTokens = 0;
  let reportedPromptTps = 0;
  let reportedGenTps = 0;
  let assistantText = "";

  const inspectLine = (rawLine: string) => {
    const trimmed = rawLine.trim();
    if (!trimmed) return;
    if (trimmed.startsWith(":")) {
      if (trimmed.includes("waking") || trimmed.includes("loading")) {
        sawColdKeepalive = true;
      }
      return;
    }
    if (!trimmed.startsWith("data:")) return;
    const dataStr = trimmed.slice(5).trim();
    if (!dataStr || dataStr === "[DONE]") return;

    let parsed: Record<string, unknown>;
    try {
      parsed = JSON.parse(dataStr) as Record<string, unknown>;
    } catch {
      return;
    }

    if (parsed.error && typeof parsed.error === "object") {
      const msg = (parsed.error as { message?: string }).message ?? "Upstream SSE error";
      throw new Error(msg);
    }

    const choices = Array.isArray(parsed.choices)
      ? (parsed.choices as Array<Record<string, unknown>>)
      : [];
    for (const choice of choices) {
      const delta =
        choice.delta && typeof choice.delta === "object"
          ? (choice.delta as Record<string, unknown>)
          : undefined;
      if (!delta) continue;
      const content = typeof delta.content === "string" ? delta.content : "";
      const reasoning =
        typeof delta.reasoning_content === "string"
          ? delta.reasoning_content
          : typeof delta.reasoning === "string"
            ? delta.reasoning
            : "";
      const hasTools = Array.isArray(delta.tool_calls) && delta.tool_calls.length > 0;
      if (content.length > 0) {
        assistantText += content;
      }
      if (firstDeltaMs === null && (content.length > 0 || reasoning.length > 0 || hasTools)) {
        firstDeltaMs = Math.max(1, Math.round(performance.now() - started));
      }
    }

    const usage =
      parsed.usage && typeof parsed.usage === "object"
        ? (parsed.usage as Record<string, unknown>)
        : undefined;
    if (usage) {
      if (typeof usage.prompt_tokens === "number") promptTokens = usage.prompt_tokens;
      if (typeof usage.completion_tokens === "number") completionTokens = usage.completion_tokens;
      const details =
        usage.prompt_tokens_details && typeof usage.prompt_tokens_details === "object"
          ? (usage.prompt_tokens_details as Record<string, unknown>)
          : undefined;
      if (details && typeof details.cached_tokens === "number") {
        cachedTokens = details.cached_tokens;
      }
      if (
        typeof usage.prompt_tokens_per_second === "number" &&
        usage.prompt_tokens_per_second > 0
      ) {
        reportedPromptTps = usage.prompt_tokens_per_second;
      }
      if (
        typeof usage.generation_tokens_per_second === "number" &&
        usage.generation_tokens_per_second > 0
      ) {
        reportedGenTps = usage.generation_tokens_per_second;
      }
    }

    const timings =
      parsed.timings && typeof parsed.timings === "object"
        ? (parsed.timings as Record<string, unknown>)
        : undefined;
    if (timings) {
      if (typeof timings.cache_n === "number" && timings.cache_n > cachedTokens) {
        cachedTokens = timings.cache_n;
      }
      if (typeof timings.prompt_per_second === "number" && timings.prompt_per_second > 0) {
        reportedPromptTps = timings.prompt_per_second;
      }
      if (typeof timings.predicted_per_second === "number" && timings.predicted_per_second > 0) {
        reportedGenTps = timings.predicted_per_second;
      }
    }
  };

  try {
    const res = await fetch(`${baseUrl}/v1/chat/completions`, {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: `Bearer ${params.apiKey}`,
      },
      body: JSON.stringify({
        model: params.modelId,
        stream: true,
        stream_options: { include_usage: true },
        max_tokens: 256,
        ...(params.tools && params.tools.length > 0 ? { tools: params.tools } : {}),
        messages: params.messages,
      }),
      signal: controller.signal,
    });

    if (!res.ok || !res.body) {
      const txt = await res.text().catch(() => "");
      return {
        ok: false,
        error: `HTTP ${res.status}: ${txt}`,
        assistantReply: "",
        sawColdKeepalive,
        ttftMs: 0,
        durationMs: Math.round(performance.now() - started),
        promptTokens: 0,
        completionTokens: 0,
        cachedTokens: 0,
        promptTokPerSec: 0,
        generationTokPerSec: 0,
      };
    }

    const reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buf = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      buf += decoder.decode(value, { stream: true });
      let nl = buf.indexOf("\n");
      while (nl !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        inspectLine(line);
        nl = buf.indexOf("\n");
      }
    }
    buf += decoder.decode();
    if (buf.trim().length > 0) {
      inspectLine(buf);
    }

    const durationMs = Math.max(1, Math.round(performance.now() - started));
    const ttftMs = firstDeltaMs ?? durationMs;
    const uncachedPrompt = Math.max(0, promptTokens - cachedTokens);
    const promptTokPerSec =
      reportedPromptTps > 0
        ? reportedPromptTps
        : uncachedPrompt > 0 && ttftMs > 0
          ? uncachedPrompt / (ttftMs / 1000)
          : 0;
    const genWindowMs = Math.max(0, durationMs - ttftMs);
    const generationTokPerSec =
      reportedGenTps > 0
        ? reportedGenTps
        : completionTokens > 1 && genWindowMs > 0
          ? (completionTokens - 1) / (genWindowMs / 1000)
          : 0;

    return {
      ok: true,
      assistantReply: assistantText || "OK",
      sawColdKeepalive,
      ttftMs,
      durationMs,
      promptTokens,
      completionTokens,
      cachedTokens,
      promptTokPerSec,
      generationTokPerSec,
    };
  } catch (err) {
    return {
      ok: false,
      error: err instanceof Error ? err.message : String(err),
      assistantReply: "",
      sawColdKeepalive,
      ttftMs: 0,
      durationMs: Math.round(performance.now() - started),
      promptTokens: 0,
      completionTokens: 0,
      cachedTokens: 0,
      promptTokPerSec: 0,
      generationTokPerSec: 0,
    };
  } finally {
    clearTimeout(timer);
  }
}

function median(values: number[]): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[mid]! : Math.round((sorted[mid - 1]! + sorted[mid]!) / 2);
}

export async function runSessionReplaySuite(params: {
  fixture: SessionReplayFixture;
  streamTiers: number[];
  gatewayUrl: string;
  apiKey: string;
  harnessModelId: string;
  baseModelId: string;
  providerId?: string;
  engine?: string;
  timeoutMs: number;
}): Promise<{
  report: SessionReplayReport;
  results: TaskEvaluationResult[];
}> {
  const tiers: SessionReplayTierSummary[] = [];
  const results: TaskEvaluationResult[] = [];

  for (let tierIdx = 0; tierIdx < params.streamTiers.length; tierIdx += 1) {
    const streams = params.streamTiers[tierIdx]!;
    const tierStart = performance.now();
    const errors: string[] = [];

    const perStreamRuns = await Promise.all(
      Array.from({ length: streams }, async (_unused, streamIdx) => {
        const messages: SessionReplayMessage[] = [];
        if (params.fixture.system) {
          messages.push({ role: "system", content: params.fixture.system });
        }
        const turnMetrics: SingleTurnMetrics[] = [];
        for (let turnIdx = 0; turnIdx < params.fixture.turns.length; turnIdx += 1) {
          const turnMessages = params.fixture.turns[turnIdx]!.map((m, msgIdx) => {
            // Tag stream index on the first user turn when streams > 1 so concurrent sessions stay realistic
            // while sharing the identical system + tool-schema prefix.
            if (streams > 1 && turnIdx === 0 && msgIdx === 0 && m.role === "user" && m.content) {
              return { ...m, content: `[session ${streamIdx + 1}] ${m.content}` };
            }
            return { ...m };
          });
          messages.push(...turnMessages);

          const metrics = await executeStreamedReplayTurn({
            gatewayUrl: params.gatewayUrl,
            apiKey: params.apiKey,
            modelId: params.harnessModelId,
            messages,
            tools: params.fixture.tools,
            timeoutMs: params.timeoutMs,
          });
          turnMetrics.push(metrics);
          if (!metrics.ok) {
            errors.push(
              `tier=${streams} stream=${streamIdx + 1} turn=${turnIdx + 1}: ${metrics.error ?? "failed"}`,
            );
            break;
          }
          messages.push({ role: "assistant", content: metrics.assistantReply });
        }
        return turnMetrics;
      }),
    );

    const wallClockMs = Math.max(1, Math.round(performance.now() - tierStart));
    const flat = perStreamRuns.flat();
    const totalRequests = streams * params.fixture.turns.length;
    const okTurns = flat.filter((m) => m.ok);
    const completedRequests = okTurns.length;
    const failedRequests = totalRequests - completedRequests;

    let coldTtftMs = 0;
    const allTtfts: number[] = [];
    const warmTtfts: number[] = [];
    let promptTokens = 0;
    let completionTokens = 0;
    let cachedTokens = 0;
    let promptTpsSum = 0;
    let promptTpsCount = 0;
    let genTpsSum = 0;
    let genTpsCount = 0;

    okTurns.forEach((m, idx) => {
      promptTokens += m.promptTokens;
      completionTokens += m.completionTokens;
      cachedTokens += m.cachedTokens;
      if (m.ttftMs > 0) {
        allTtfts.push(m.ttftMs);
        if (m.sawColdKeepalive || (tierIdx === 0 && idx === 0 && coldTtftMs === 0)) {
          coldTtftMs = Math.max(coldTtftMs, m.ttftMs);
        } else {
          warmTtfts.push(m.ttftMs);
        }
      }
      if (m.promptTokPerSec > 0) {
        promptTpsSum += m.promptTokPerSec;
        promptTpsCount += 1;
      }
      if (m.generationTokPerSec > 0) {
        genTpsSum += m.generationTokPerSec;
        genTpsCount += 1;
      }
    });

    const warmSamples = warmTtfts.length > 0 ? warmTtfts : allTtfts;
    const avgTtftMs =
      allTtfts.length > 0 ? Math.round(allTtfts.reduce((a, b) => a + b, 0) / allTtfts.length) : 0;
    const avgWarmTtftMs =
      warmSamples.length > 0
        ? Math.round(warmSamples.reduce((a, b) => a + b, 0) / warmSamples.length)
        : 0;
    const p50WarmTtftMs = median(warmSamples);
    const cacheHitPct =
      promptTokens > 0 ? Number(((cachedTokens / promptTokens) * 100).toFixed(1)) : 0;
    const avgPromptTokPerSec =
      promptTpsCount > 0 ? Number((promptTpsSum / promptTpsCount).toFixed(1)) : 0;
    const avgGenerationTokPerSec =
      genTpsCount > 0 ? Number((genTpsSum / genTpsCount).toFixed(1)) : 0;
    const clusterGenerationTokPerSec =
      completionTokens > 0 ? Number((completionTokens / (wallClockMs / 1000)).toFixed(1)) : 0;

    tiers.push({
      streams,
      turnsPerStream: params.fixture.turns.length,
      totalRequests,
      completedRequests,
      failedRequests,
      wallClockMs,
      coldTtftMs,
      avgTtftMs,
      avgWarmTtftMs,
      p50WarmTtftMs,
      promptTokens,
      completionTokens,
      cachedTokens,
      cacheHitPct,
      avgPromptTokPerSec,
      avgGenerationTokPerSec,
      clusterGenerationTokPerSec,
    });

    const resolved = failedRequests === 0 && completedRequests === totalRequests;
    results.push({
      instanceId: `session-replay-streams-${streams}`,
      language: "other",
      status: resolved ? "resolved" : "harness_error",
      resolved,
      modelPatch: "",
      durationMs: wallClockMs,
      turns: completedRequests,
      graderOutput: resolved
        ? `Completed ${completedRequests}/${totalRequests} streamed turns (warmTtft=${avgWarmTtftMs}ms, clusterGen=${clusterGenerationTokPerSec} tok/s)`
        : errors.join("\n"),
    });
  }

  return {
    report: {
      fixtureId: params.fixture.id,
      modelId: params.baseModelId,
      ...(params.providerId ? { providerId: params.providerId } : {}),
      ...(params.engine ? { engine: params.engine } : {}),
      tiers,
    },
    results,
  };
}

export async function writeSessionReplayArtifact(
  outputDir: string,
  report: SessionReplayReport,
): Promise<string> {
  await mkdir(outputDir, { recursive: true });
  const replayPath = join(outputDir, "replay.json");
  await writeFile(replayPath, `${JSON.stringify(report, null, 2)}\n`, "utf8");
  return replayPath;
}
