import type {
  BenchTask,
  HarnessAdapter,
  HarnessRunOptions,
  TaskEvaluationResult,
} from "./types.ts";
import {
  captureUnifiedGitDiff,
  execCommand,
  materializeGitWorkspace,
  writeWorkspaceFiles,
} from "./workspace.ts";

export const LOCAL_POLYGLOT_TASKS: BenchTask[] = [
  {
    instanceId: "polyglot-ts-ttl-lru",
    language: "typescript",
    problemStatement: [
      "Fix two bugs in `src/ttl_cache.ts` (`TtlLruCache`):",
      "1. An entry whose `expiresAt` equals `nowMs` (`nowMs >= entry.expiresAt`) must be treated as expired, deleted, and return `undefined`.",
      "2. `get(key, nowMs)` on a live entry must refresh its LRU recency order so `set(...)` evicts the least-recently-used key when `maxSize` is exceeded, and overwriting an existing key in `set` must refresh its position without evicting another key.",
    ].join("\n"),
    workspaceFiles: {
      "package.json": JSON.stringify(
        { name: "polyglot-ts-ttl-lru", private: true, type: "module" },
        null,
        2,
      ),
      "src/ttl_cache.ts": [
        "interface CacheEntry<V> {",
        "  value: V;",
        "  expiresAt: number;",
        "}",
        "",
        "export class TtlLruCache<K, V> {",
        "  private readonly maxSize: number;",
        "  private readonly store = new Map<K, CacheEntry<V>>();",
        "",
        "  constructor(maxSize: number) {",
        "    if (maxSize < 1) throw new Error('maxSize must be >= 1');",
        "    this.maxSize = maxSize;",
        "  }",
        "",
        "  get(key: K, nowMs: number): V | undefined {",
        "    const entry = this.store.get(key);",
        "    if (!entry) return undefined;",
        "    if (nowMs > entry.expiresAt) {",
        "      this.store.delete(key);",
        "      return undefined;",
        "    }",
        "    return entry.value;",
        "  }",
        "",
        "  set(key: K, value: V, ttlMs: number, nowMs: number): void {",
        "    if (!this.store.has(key) && this.store.size >= this.maxSize) {",
        "      const oldestKey = this.store.keys().next().value;",
        "      if (oldestKey !== undefined) {",
        "        this.store.delete(oldestKey);",
        "      }",
        "    }",
        "    this.store.set(key, { value, expiresAt: nowMs + ttlMs });",
        "  }",
        "",
        "  get size(): number {",
        "    return this.store.size;",
        "  }",
        "}",
        "",
      ].join("\n"),
      "src/ttl_cache.test.ts": [
        "import { expect, test } from 'bun:test';",
        "import { TtlLruCache } from './ttl_cache.ts';",
        "",
        "test('stores and retrieves live values', () => {",
        "  const cache = new TtlLruCache<string, number>(2);",
        "  cache.set('a', 1, 100, 1000);",
        "  expect(cache.get('a', 1050)).toBe(1);",
        "});",
        "",
      ].join("\n"),
    },
    verificationFiles: {
      "src/ttl_cache.verify.test.ts": [
        "import { expect, test } from 'bun:test';",
        "import { TtlLruCache } from './ttl_cache.ts';",
        "",
        "test('expires entries at exact boundary nowMs === expiresAt', () => {",
        "  const cache = new TtlLruCache<string, string>(2);",
        "  cache.set('token', 'abc', 50, 1000);",
        "  expect(cache.get('token', 1049)).toBe('abc');",
        "  expect(cache.get('token', 1050)).toBeUndefined();",
        "  expect(cache.size).toBe(0);",
        "});",
        "",
        "test('refreshes LRU recency on get and overwrite', () => {",
        "  const cache = new TtlLruCache<string, number>(2);",
        "  cache.set('a', 1, 500, 0);",
        "  cache.set('b', 2, 500, 0);",
        "  expect(cache.get('a', 10)).toBe(1); // promotes 'a', so 'b' is now oldest",
        "  cache.set('c', 3, 500, 20);",
        "  expect(cache.get('a', 30)).toBe(1);",
        "  expect(cache.get('b', 30)).toBeUndefined();",
        "  expect(cache.get('c', 30)).toBe(3);",
        "",
        "  // Overwriting 'a' promotes 'a', making 'c' oldest",
        "  cache.set('a', 10, 500, 40);",
        "  cache.set('d', 4, 500, 50);",
        "  expect(cache.get('a', 60)).toBe(10);",
        "  expect(cache.get('c', 60)).toBeUndefined();",
        "  expect(cache.get('d', 60)).toBe(4);",
        "});",
        "",
      ].join("\n"),
    },
    testCommand: ["bun", "test"],
  },
  {
    instanceId: "polyglot-rs-semver-cmp",
    language: "rust",
    problemStatement: [
      "Fix `compare_versions` in `src/lib.rs`:",
      "1. Strip an optional single leading `'v'` or `'V'` prefix (e.g., `\"v1.2.0\"`).",
      "2. Parse dot-separated numeric `u64` segments (`\"1.10.0\"` must compare `Greater` than `\"1.2.0\"`). Return `None` if the string (after optional v/V prefix) is empty or any segment is empty or non-numeric (such as `\"1..0\"` or `\"1.a\"`).",
      "3. Treat missing trailing segments as `0` so `\"1.2\"` and `\"1.2.0\"` compare `Equal`.",
    ].join("\n"),
    workspaceFiles: {
      "src/lib.rs": [
        "use std::cmp::Ordering;",
        "",
        "pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {",
        "    if a.is_empty() || b.is_empty() {",
        "        return None;",
        "    }",
        "    let a_parts: Vec<&str> = a.split('.').collect();",
        "    let b_parts: Vec<&str> = b.split('.').collect();",
        "    Some(a_parts.cmp(&b_parts))",
        "}",
        "",
      ].join("\n"),
    },
    verificationFiles: {
      "tests_holdout.rs": [
        "#[path = \"src/lib.rs\"]",
        "mod solution;",
        "",
        "use std::cmp::Ordering;",
        "use solution::compare_versions;",
        "",
        "#[test]",
        "fn compares_numeric_segments_and_prefixes() {",
        "    assert_eq!(compare_versions(\"1.10.0\", \"1.2.0\"), Some(Ordering::Greater));",
        "    assert_eq!(compare_versions(\"v1.2\", \"1.2.0\"), Some(Ordering::Equal));",
        "    assert_eq!(compare_versions(\"V2.0.1\", \"v2.1.0\"), Some(Ordering::Less));",
        "    assert_eq!(compare_versions(\"0.0.0\", \"0\"), Some(Ordering::Equal));",
        "}",
        "",
        "#[test]",
        "fn rejects_invalid_inputs() {",
        "    assert_eq!(compare_versions(\"\", \"1.0\"), None);",
        "    assert_eq!(compare_versions(\"v\", \"1.0\"), None);",
        "    assert_eq!(compare_versions(\"1..2\", \"1.2\"), None);",
        "    assert_eq!(compare_versions(\"1.2-alpha\", \"1.2\"), None);",
        "}",
        "",
      ].join("\n"),
    },
    testCommand: [
      "sh",
      "-c",
      "rustc --edition 2021 --test tests_holdout.rs -o ./verify_semver && ./verify_semver",
    ],
  },
];

export async function gradePolyglotPatch(
  task: BenchTask,
  modelPatch: string,
  durationMs: number,
  turns: number,
  gradeTimeoutMs = 30_000,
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

  const clean = await materializeGitWorkspace(task);
  try {
    const applyRes = await execCommand(
      ["git", "apply", "--whitespace=nowarn", "-"],
      {
        cwd: clean.workdir,
        stdinText: modelPatch.endsWith("\n") ? modelPatch : `${modelPatch}\n`,
        timeoutMs: 10_000,
      },
    );
    if (applyRes.exitCode !== 0) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "apply_failed",
        resolved: false,
        modelPatch,
        durationMs,
        turns,
        graderOutput: `git apply failed: ${applyRes.stderr}`,
      };
    }

    if (task.verificationFiles) {
      await writeWorkspaceFiles(clean.workdir, task.verificationFiles);
    }

    const cmd = task.testCommand ?? ["bun", "test"];
    const testRes = await execCommand(cmd, {
      cwd: clean.workdir,
      timeoutMs: gradeTimeoutMs,
    });

    const combinedOutput = `${testRes.stdout}\n${testRes.stderr}`.trim();
    if (testRes.timedOut) {
      return {
        instanceId: task.instanceId,
        language: task.language,
        status: "timeout",
        resolved: false,
        modelPatch,
        durationMs,
        turns,
        graderOutput: `Verification command timed out:\n${combinedOutput}`,
      };
    }

    const resolved = testRes.exitCode === 0;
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
    await clean.cleanup();
  }
}

export async function evaluatePolyglotTask(
  task: BenchTask,
  harness: HarnessAdapter,
  options: Omit<HarnessRunOptions, "workdir" | "problemStatement">,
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
        graderOutput: `${runRes.error ?? "Harness failed"}\n${runRes.logs}`.trim(),
      };
    }

    return await gradePolyglotPatch(task, modelPatch, durationMs, runRes.turns);
  } finally {
    await ws.cleanup();
  }
}
