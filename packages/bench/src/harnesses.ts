import { mkdir, mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, relative } from "node:path";
import type { HarnessAdapter, HarnessKind, HarnessRunOptions, HarnessRunResult } from "./types.ts";
import { execCommand, resolveSafeWorkspacePath } from "./workspace.ts";

interface ChatMessage {
  role: "system" | "user" | "assistant" | "tool";
  content?: string | null;
  tool_calls?: Array<{
    id: string;
    type: "function";
    function: { name: string; arguments: string };
  }>;
  tool_call_id?: string;
}

const AGENT_LOOP_TOOLS = [
  {
    type: "function",
    function: {
      name: "list_files",
      description: "List all relative file paths in the workspace.",
      parameters: {
        type: "object",
        properties: {},
      },
    },
  },
  {
    type: "function",
    function: {
      name: "read_file",
      description: "Read the UTF-8 contents of a file in the workspace.",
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
      name: "write_file",
      description: "Create or overwrite a file in the workspace with complete contents.",
      parameters: {
        type: "object",
        properties: {
          path: { type: "string", description: "Relative file path" },
          content: { type: "string", description: "Full file contents" },
        },
        required: ["path", "content"],
      },
    },
  },
  {
    type: "function",
    function: {
      name: "edit_file",
      description: "Replace an exact target string in an existing workspace file.",
      parameters: {
        type: "object",
        properties: {
          path: { type: "string", description: "Relative file path" },
          target: {
            type: "string",
            description: "Exact existing text to replace",
          },
          replacement: { type: "string", description: "Replacement text" },
        },
        required: ["path", "target", "replacement"],
      },
    },
  },
] as const;

async function listWorkspaceFilesRecursive(
  rootDir: string,
  currentDir = rootDir,
): Promise<string[]> {
  const entries = await readdir(currentDir, { withFileTypes: true });
  const results: string[] = [];
  for (const entry of entries) {
    if (entry.name === ".git" || entry.name === "node_modules" || entry.name === "target") {
      continue;
    }
    const full = join(currentDir, entry.name);
    if (entry.isDirectory()) {
      const nested = await listWorkspaceFilesRecursive(rootDir, full);
      results.push(...nested);
    } else if (entry.isFile()) {
      results.push(relative(rootDir, full));
    }
  }
  return results.sort();
}

async function executeWorkspaceTool(
  workdir: string,
  name: string,
  rawArgs: string,
): Promise<string> {
  const args = (rawArgs.trim() ? JSON.parse(rawArgs) : {}) as Record<string, unknown>;
  switch (name) {
    case "list_files": {
      const files = await listWorkspaceFilesRecursive(workdir);
      return JSON.stringify({ files });
    }
    case "read_file": {
      const path = String(args.path ?? "");
      const target = resolveSafeWorkspacePath(workdir, path);
      const content = await readFile(target, "utf8");
      return content;
    }
    case "write_file": {
      const path = String(args.path ?? "");
      const content = String(args.content ?? "");
      const target = resolveSafeWorkspacePath(workdir, path);
      await mkdir(dirname(target), { recursive: true });
      await writeFile(target, content, "utf8");
      return `Wrote ${path} (${content.length} bytes)`;
    }
    case "edit_file": {
      const path = String(args.path ?? "");
      const targetText = String(args.target ?? "");
      const replacement = String(args.replacement ?? "");
      const filePath = resolveSafeWorkspacePath(workdir, path);
      const existing = await readFile(filePath, "utf8");
      if (!existing.includes(targetText)) {
        return `Error: target text not found in ${path}`;
      }
      const updated = existing.replace(targetText, replacement);
      await writeFile(filePath, updated, "utf8");
      return `Edited ${path}`;
    }
    default:
      return `Error: unknown tool '${name}'`;
  }
}

async function streamChatTurn(
  gatewayUrl: string,
  apiKey: string,
  modelId: string,
  messages: ChatMessage[],
  remainingMs: number,
): Promise<{
  content: string;
  toolCalls: Array<{
    id: string;
    type: "function";
    function: { name: string; arguments: string };
  }>;
}> {
  const url = `${gatewayUrl.replace(/\/+$/, "")}/v1/chat/completions`;
  const res = await fetch(url, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: `Bearer ${apiKey}`,
    },
    body: JSON.stringify({
      model: modelId,
      stream: true,
      temperature: 0,
      messages,
      tools: AGENT_LOOP_TOOLS,
      tool_choice: "auto",
    }),
    signal: AbortSignal.timeout(Math.max(500, remainingMs)),
  });

  if (!res.ok) {
    const errBody = await res.text().catch(() => "");
    throw new Error(`Gateway returned HTTP ${res.status}: ${errBody}`);
  }
  if (!res.body) {
    throw new Error("Gateway returned empty SSE response body");
  }

  const decoder = new TextDecoder();
  let lineBuffer = "";
  let content = "";
  const toolMap = new Map<number, { id: string; name: string; arguments: string }>();

  const processLine = (rawLine: string) => {
    const trimmed = rawLine.trim();
    if (!trimmed.startsWith("data:")) return;
    const data = trimmed.slice(5).trim();
    if (!data || data === "[DONE]") return;
    let parsed: {
      error?: { message?: string };
      choices?: Array<{
        delta?: {
          content?: string | null;
          tool_calls?: Array<{
            index?: number;
            id?: string;
            function?: { name?: string; arguments?: string };
          }>;
        };
      }>;
    };
    try {
      parsed = JSON.parse(data);
    } catch {
      return;
    }
    if (parsed.error?.message) {
      throw new Error(`Stream error: ${parsed.error.message}`);
    }
    const delta = parsed.choices?.[0]?.delta;
    if (!delta) return;
    if (delta.content) {
      content += delta.content;
    }
    if (Array.isArray(delta.tool_calls)) {
      for (let i = 0; i < delta.tool_calls.length; i++) {
        const tc = delta.tool_calls[i];
        if (!tc) continue;
        const idx = tc.index ?? i;
        const existing = toolMap.get(idx) ?? {
          id: "",
          name: "",
          arguments: "",
        };
        if (tc.id) existing.id = tc.id;
        if (tc.function?.name) existing.name += tc.function.name;
        if (tc.function?.arguments) existing.arguments += tc.function.arguments;
        toolMap.set(idx, existing);
      }
    }
  };

  for await (const chunk of res.body) {
    lineBuffer += decoder.decode(chunk, { stream: true });
    let nl = lineBuffer.indexOf("\n");
    while (nl !== -1) {
      const line = lineBuffer.slice(0, nl);
      lineBuffer = lineBuffer.slice(nl + 1);
      processLine(line);
      nl = lineBuffer.indexOf("\n");
    }
  }
  lineBuffer += decoder.decode();
  if (lineBuffer.trim()) {
    processLine(lineBuffer);
  }

  const orderedToolCalls = Array.from(toolMap.entries())
    .sort(([a], [b]) => a - b)
    .filter(([, v]) => v.name.length > 0)
    .map(([idx, v]) => ({
      id: v.id || `call_${idx}`,
      type: "function" as const,
      function: {
        name: v.name,
        arguments: v.arguments || "{}",
      },
    }));

  return { content, toolCalls: orderedToolCalls };
}

export class AgentLoopHarness implements HarnessAdapter {
  readonly kind = "agent-loop" as const;

  async run(opts: HarnessRunOptions): Promise<HarnessRunResult> {
    const maxTurns = opts.maxTurns ?? 8;
    const deadline = Date.now() + opts.timeoutMs;
    const logs: string[] = [];

    const messages: ChatMessage[] = [
      {
        role: "system",
        content:
          "You are an autonomous software engineer solving a repository bugfix task. " +
          "Inspect the workspace files using list_files and read_file, then fix the implementation in place using edit_file or write_file. " +
          "Do not delete tests. Stop calling tools once the fix is saved.",
      },
      {
        role: "user",
        content: opts.problemStatement,
      },
    ];

    let turns = 0;
    try {
      while (turns < maxTurns) {
        const remainingMs = deadline - Date.now();
        if (remainingMs <= 0) {
          return {
            ok: false,
            timedOut: true,
            turns,
            error: "Agent loop timed out",
            logs: logs.join("\n"),
          };
        }

        turns += 1;
        const step = await streamChatTurn(
          opts.gatewayUrl,
          opts.apiKey,
          opts.modelId,
          messages,
          remainingMs,
        );

        logs.push(
          `[turn ${turns}] content=${JSON.stringify(step.content.slice(0, 160))} tools=${step.toolCalls.length}`,
        );

        if (step.toolCalls.length === 0) {
          return {
            ok: true,
            timedOut: false,
            turns,
            logs: logs.join("\n"),
          };
        }

        const normalizedCalls = step.toolCalls.map((tc, i) => ({
          ...tc,
          id: tc.id || `call_${turns}_${i}`,
        }));

        messages.push({
          role: "assistant",
          content: step.content || null,
          tool_calls: normalizedCalls,
        });

        for (const tc of normalizedCalls) {
          let toolResult: string;
          try {
            toolResult = await executeWorkspaceTool(
              opts.workdir,
              tc.function.name,
              tc.function.arguments,
            );
          } catch (err) {
            toolResult = `Tool error: ${err instanceof Error ? err.message : String(err)}`;
          }
          logs.push(`[tool ${tc.function.name}] -> ${toolResult.slice(0, 160)}`);
          messages.push({
            role: "tool",
            tool_call_id: tc.id,
            content: toolResult,
          });
        }
      }

      return {
        ok: true,
        timedOut: false,
        turns,
        logs: logs.join("\n"),
      };
    } catch (err) {
      const isTimeout =
        err instanceof Error &&
        (err.name === "TimeoutError" || err.name === "AbortError" || Date.now() >= deadline);
      return {
        ok: false,
        timedOut: isTimeout,
        turns,
        error: err instanceof Error ? err.message : String(err),
        logs: logs.join("\n"),
      };
    }
  }
}

abstract class SubprocessCliHarness implements HarnessAdapter {
  abstract readonly kind: HarnessKind;

  protected abstract prepareHomeAndCommand(
    isolatedHome: string,
    opts: HarnessRunOptions,
  ): Promise<string[]>;

  async run(opts: HarnessRunOptions): Promise<HarnessRunResult> {
    const isolatedHome = await mkdtemp(join(tmpdir(), `neargpu-${this.kind}-home-`));
    try {
      const cmd = await this.prepareHomeAndCommand(isolatedHome, opts);
      const res = await execCommand(cmd, {
        cwd: opts.workdir,
        timeoutMs: opts.timeoutMs,
        env: {
          PATH: process.env.PATH ?? "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
          HOME: isolatedHome,
          XDG_CONFIG_HOME: join(isolatedHome, ".config"),
          NGPU_API_KEY: opts.apiKey,
        },
      });

      const combinedLogs = `${res.stdout}\n${res.stderr}`.trim();
      if (res.timedOut) {
        return {
          ok: false,
          timedOut: true,
          turns: 1,
          error: `${this.kind} CLI timed out after ${opts.timeoutMs}ms`,
          logs: combinedLogs,
        };
      }
      if (res.exitCode !== 0) {
        return {
          ok: false,
          timedOut: false,
          turns: 1,
          error: `${this.kind} exited with code ${res.exitCode}`,
          logs: combinedLogs,
        };
      }
      return {
        ok: true,
        timedOut: false,
        turns: 1,
        logs: combinedLogs,
      };
    } catch (err) {
      return {
        ok: false,
        timedOut: false,
        turns: 0,
        error: err instanceof Error ? err.message : String(err),
        logs: "",
      };
    } finally {
      await rm(isolatedHome, { recursive: true, force: true });
    }
  }
}

export const DEFAULT_HARNESS_CONTEXT_LENGTH = 32768;

function resolveHarnessContext(opts: HarnessRunOptions): {
  contextLength: number;
  maxOutputTokens: number;
} {
  const contextLength =
    typeof opts.contextLength === "number" &&
    Number.isInteger(opts.contextLength) &&
    opts.contextLength > 0
      ? opts.contextLength
      : DEFAULT_HARNESS_CONTEXT_LENGTH;
  const maxOutputTokens = Math.min(8192, Math.max(512, Math.floor(contextLength / 4)));
  return { contextLength, maxOutputTokens };
}

export class OpenCodeHarness extends SubprocessCliHarness {
  readonly kind = "opencode" as const;

  protected async prepareHomeAndCommand(
    isolatedHome: string,
    opts: HarnessRunOptions,
  ): Promise<string[]> {
    const { contextLength, maxOutputTokens } = resolveHarnessContext(opts);
    const cfgDir = join(isolatedHome, ".config", "opencode");
    await mkdir(cfgDir, { recursive: true });
    await writeFile(
      join(cfgDir, "opencode.json"),
      JSON.stringify(
        {
          $schema: "https://opencode.ai/config.json",
          model: `neargpu/${opts.modelId}`,
          compaction: {
            background: false,
          },
          provider: {
            neargpu: {
              npm: "@ai-sdk/openai-compatible",
              name: "nearGPU",
              options: {
                baseURL: `${opts.gatewayUrl.replace(/\/+$/, "")}/v1`,
                apiKey: "{env:NGPU_API_KEY}",
              },
              models: {
                [opts.modelId]: {
                  name: opts.modelId,
                  tool_call: true,
                  limit: { context: contextLength, output: maxOutputTokens },
                },
              },
            },
          },
        },
        null,
        2,
      ),
      "utf8",
    );

    const bin = opts.binaryOverride ?? "opencode";
    return [bin, "run", "-m", `neargpu/${opts.modelId}`, opts.problemStatement];
  }
}

export class PiHarness extends SubprocessCliHarness {
  readonly kind = "pi" as const;

  protected async prepareHomeAndCommand(
    isolatedHome: string,
    opts: HarnessRunOptions,
  ): Promise<string[]> {
    const { contextLength, maxOutputTokens } = resolveHarnessContext(opts);
    const cfgDir = join(isolatedHome, ".pi", "agent");
    await mkdir(cfgDir, { recursive: true });
    await writeFile(
      join(cfgDir, "models.json"),
      JSON.stringify(
        {
          providers: {
            neargpu: {
              name: "nearGPU",
              baseUrl: `${opts.gatewayUrl.replace(/\/+$/, "")}/v1`,
              api: "openai-completions",
              apiKey: "$NGPU_API_KEY",
              models: [
                {
                  id: opts.modelId,
                  name: opts.modelId,
                  contextWindow: contextLength,
                  maxTokens: maxOutputTokens,
                  input: ["text"],
                },
              ],
            },
          },
        },
        null,
        2,
      ),
      "utf8",
    );

    const bin = opts.binaryOverride ?? "pi";
    return [bin, "--provider", "neargpu", "--model", opts.modelId, "-p", opts.problemStatement];
  }
}

export class FxHarness extends SubprocessCliHarness {
  readonly kind = "fx" as const;

  protected async prepareHomeAndCommand(
    isolatedHome: string,
    opts: HarnessRunOptions,
  ): Promise<string[]> {
    const { contextLength, maxOutputTokens } = resolveHarnessContext(opts);
    const cfgDir = join(isolatedHome, ".fx");
    await mkdir(cfgDir, { recursive: true });
    await writeFile(
      join(cfgDir, "settings.json"),
      JSON.stringify(
        {
          provider: "neargpu",
          providers: {
            neargpu: {
              protocol: "openai-chat-completions",
              base_url: `${opts.gatewayUrl.replace(/\/+$/, "")}/v1`,
              auth: { type: "bearer", env: "NGPU_API_KEY" },
              model_metadata: {
                [opts.modelId]: {
                  context_window: contextLength,
                  max_output_tokens: maxOutputTokens,
                  supports_tool_use: true,
                },
              },
            },
          },
          models: { neargpu: opts.modelId },
        },
        null,
        2,
      ),
      "utf8",
    );

    const bin = opts.binaryOverride ?? "fx";
    return [bin, opts.problemStatement];
  }
}

export function createHarnessAdapter(kind: HarnessKind): HarnessAdapter {
  switch (kind) {
    case "agent-loop":
      return new AgentLoopHarness();
    case "opencode":
      return new OpenCodeHarness();
    case "pi":
      return new PiHarness();
    case "fx":
      return new FxHarness();
  }
}
