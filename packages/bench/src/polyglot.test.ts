import { describe, expect, test } from "bun:test";
import { chmod, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  AgentLoopHarness,
  createHarnessAdapter,
  evaluatePolyglotTask,
  gradePolyglotPatch,
  LOCAL_POLYGLOT_TASKS,
  materializeGitWorkspace,
  captureUnifiedGitDiff,
} from "./index.ts";

describe("@neargpu/bench offline local-polyglot & harness adapters", () => {
  test(
    "baseline unpatched fixtures fail verification and valid patches resolve both TypeScript and Rust tasks",
    async () => {
      const tsTask = LOCAL_POLYGLOT_TASKS.find(
        (t) => t.instanceId === "polyglot-ts-ttl-lru",
      )!;
      const rsTask = LOCAL_POLYGLOT_TASKS.find(
        (t) => t.instanceId === "polyglot-rs-semver-cmp",
      )!;

      // 1. Empty patch -> empty_patch
      const emptyRes = await gradePolyglotPatch(tsTask, "", 10, 1);
      expect(emptyRes.status).toBe("empty_patch");
      expect(emptyRes.resolved).toBe(false);

      // 2. Malformed patch -> apply_failed
      const badPatchRes = await gradePolyglotPatch(
        tsTask,
        "diff --git a/src/ttl_cache.ts b/src/ttl_cache.ts\n--- a/src/ttl_cache.ts\n+++ b/src/ttl_cache.ts\n@@ -1,1 +1,1 @@\n-NON_EXISTENT_LINE\n+REPLACED\n",
        10,
        1,
      );
      expect(badPatchRes.status).toBe("apply_failed");

      // 3. Valid TypeScript fix -> resolved
      const tsWs = await materializeGitWorkspace(tsTask);
      try {
        await writeFile(
          join(tsWs.workdir, "src/ttl_cache.ts"),
          [
            "interface CacheEntry<V> { value: V; expiresAt: number; }",
            "export class TtlLruCache<K, V> {",
            "  private readonly maxSize: number;",
            "  private readonly store = new Map<K, CacheEntry<V>>();",
            "  constructor(maxSize: number) {",
            "    if (maxSize < 1) throw new Error('maxSize must be >= 1');",
            "    this.maxSize = maxSize;",
            "  }",
            "  get(key: K, nowMs: number): V | undefined {",
            "    const entry = this.store.get(key);",
            "    if (!entry) return undefined;",
            "    if (nowMs >= entry.expiresAt) {",
            "      this.store.delete(key);",
            "      return undefined;",
            "    }",
            "    this.store.delete(key);",
            "    this.store.set(key, entry);",
            "    return entry.value;",
            "  }",
            "  set(key: K, value: V, ttlMs: number, nowMs: number): void {",
            "    if (this.store.has(key)) {",
            "      this.store.delete(key);",
            "    } else if (this.store.size >= this.maxSize) {",
            "      const oldestKey = this.store.keys().next().value;",
            "      if (oldestKey !== undefined) this.store.delete(oldestKey);",
            "    }",
            "    this.store.set(key, { value, expiresAt: nowMs + ttlMs });",
            "  }",
            "  get size(): number { return this.store.size; }",
            "}",
            "",
          ].join("\n"),
          "utf8",
        );
        const tsPatch = await captureUnifiedGitDiff(
          tsWs.workdir,
          tsWs.baseCommit,
        );
        const tsGrade = await gradePolyglotPatch(tsTask, tsPatch, 25, 2);
        expect(tsGrade.status).toBe("resolved");
        expect(tsGrade.resolved).toBe(true);
      } finally {
        await tsWs.cleanup();
      }

      // 4. Valid Rust fix -> resolved (100% offline via rustc --test)
      const rsWs = await materializeGitWorkspace(rsTask);
      try {
        await writeFile(
          join(rsWs.workdir, "src/lib.rs"),
          [
            "use std::cmp::Ordering;",
            "",
            "fn parse_segments(raw: &str) -> Option<Vec<u64>> {",
            "    let stripped = raw.strip_prefix('v').or_else(|| raw.strip_prefix('V')).unwrap_or(raw);",
            "    if stripped.is_empty() { return None; }",
            "    let mut out = Vec::new();",
            "    for part in stripped.split('.') {",
            "        if part.is_empty() { return None; }",
            "        out.push(part.parse::<u64>().ok()?);",
            "    }",
            "    Some(out)",
            "}",
            "",
            "pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {",
            "    let av = parse_segments(a)?;",
            "    let bv = parse_segments(b)?;",
            "    let len = av.len().max(bv.len());",
            "    for i in 0..len {",
            "        let ai = av.get(i).copied().unwrap_or(0);",
            "        let bi = bv.get(i).copied().unwrap_or(0);",
            "        match ai.cmp(&bi) {",
            "            Ordering::Equal => continue,",
            "            non_eq => return Some(non_eq),",
            "        }",
            "    }",
            "    Some(Ordering::Equal)",
            "}",
            "",
          ].join("\n"),
          "utf8",
        );
        const rsPatch = await captureUnifiedGitDiff(
          rsWs.workdir,
          rsWs.baseCommit,
        );
        const rsGrade = await gradePolyglotPatch(rsTask, rsPatch, 40, 2);
        expect(rsGrade.status).toBe("resolved");
        expect(rsGrade.resolved).toBe(true);
      } finally {
        await rsWs.cleanup();
      }
    },
    { timeout: 20_000 },
  );

  test("AgentLoopHarness streams multi-turn tool calls over SSE and resolves task end-to-end", async () => {
    const tsTask = LOCAL_POLYGLOT_TASKS[0]!;
    let callCount = 0;

    // Mock streaming SSE Gateway returning multi-chunk tool_calls on Turn 1, then completion on Turn 2
    const server = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        callCount += 1;
        expect(req.headers.get("authorization")).toBe("Bearer ngpu_sk_mock");
        if (callCount === 1) {
          const fixedCode = [
            "interface CacheEntry<V> { value: V; expiresAt: number; }",
            "export class TtlLruCache<K, V> {",
            "  private readonly maxSize: number;",
            "  private readonly store = new Map<K, CacheEntry<V>>();",
            "  constructor(maxSize: number) { this.maxSize = maxSize; }",
            "  get(key: K, nowMs: number): V | undefined {",
            "    const entry = this.store.get(key);",
            "    if (!entry) return undefined;",
            "    if (nowMs >= entry.expiresAt) { this.store.delete(key); return undefined; }",
            "    this.store.delete(key); this.store.set(key, entry);",
            "    return entry.value;",
            "  }",
            "  set(key: K, value: V, ttlMs: number, nowMs: number): void {",
            "    if (this.store.has(key)) { this.store.delete(key); }",
            "    else if (this.store.size >= this.maxSize) {",
            "      const oldest = this.store.keys().next().value;",
            "      if (oldest !== undefined) this.store.delete(oldest);",
            "    }",
            "    this.store.set(key, { value, expiresAt: nowMs + ttlMs });",
            "  }",
            "  get size(): number { return this.store.size; }",
            "}",
          ].join("\n");
          const toolArgs = JSON.stringify({
            path: "src/ttl_cache.ts",
            content: fixedCode,
          });
          const half = Math.floor(toolArgs.length / 2);
          const sse = [
            `: keepalive\n\n`,
            `data: ${JSON.stringify({
              choices: [
                {
                  delta: {
                    tool_calls: [
                      {
                        index: 0,
                        id: "call_fix_1",
                        function: {
                          name: "write_file",
                          arguments: toolArgs.slice(0, half),
                        },
                      },
                    ],
                  },
                },
              ],
            })}\n\n`,
            `data: ${JSON.stringify({
              choices: [
                {
                  delta: {
                    tool_calls: [
                      {
                        index: 0,
                        function: { arguments: toolArgs.slice(half) },
                      },
                    ],
                  },
                },
              ],
            })}\n\n`,
            `data: [DONE]\n\n`,
          ].join("");
          return new Response(sse, {
            headers: { "Content-Type": "text/event-stream" },
          });
        }

        const doneSse = [
          `data: ${JSON.stringify({ choices: [{ delta: { content: "Fixed TtlLruCache." } }] })}\n\n`,
          `data: [DONE]\n\n`,
        ].join("");
        return new Response(doneSse, {
          headers: { "Content-Type": "text/event-stream" },
        });
      },
    });

    try {
      const harness = new AgentLoopHarness();
      const result = await evaluatePolyglotTask(tsTask, harness, {
        gatewayUrl: `http://127.0.0.1:${server.port}`,
        apiKey: "ngpu_sk_mock",
        modelId: "qwen-coder",
        timeoutMs: 15_000,
      });
      expect(result.status).toBe("resolved");
      expect(result.resolved).toBe(true);
      expect(result.turns).toBe(2);
      expect(callCount).toBe(2);
    } finally {
      server.stop(true);
    }
  });

  test("Subprocess CLI adapters isolate HOME config without polluting workspace git diff", async () => {
    const binDir = await mkdtemp(join(tmpdir(), "neargpu-mock-cli-"));
    const mockBin = join(binDir, "mock-harness.sh");
    await writeFile(
      mockBin,
      "#!/usr/bin/env bash\nset -e\necho '// patched by mock cli' >> src/lib.rs\n",
      "utf8",
    );
    await chmod(mockBin, 0o755);

    try {
      for (const kind of ["opencode", "pi", "fx"] as const) {
        const adapter = createHarnessAdapter(kind);
        const ws = await materializeGitWorkspace(LOCAL_POLYGLOT_TASKS[1]!);
        try {
          const runRes = await adapter.run({
            workdir: ws.workdir,
            gatewayUrl: "http://127.0.0.1:8080",
            apiKey: "ngpu_sk_cli_test",
            modelId: "qwen-coder",
            problemStatement: "Patch lib.rs",
            timeoutMs: 5_000,
            binaryOverride: mockBin,
          });
          expect(runRes.ok).toBe(true);
          const diff = await captureUnifiedGitDiff(ws.workdir, ws.baseCommit);
          expect(diff.includes("// patched by mock cli")).toBe(true);
          // Config written in isolated HOME must never pollute workspace git diff
          expect(diff.includes("opencode.json")).toBe(false);
          expect(diff.includes("models.json")).toBe(false);
          expect(diff.includes("settings.json")).toBe(false);
        } finally {
          await ws.cleanup();
        }
      }
    } finally {
      await rm(binDir, { recursive: true, force: true });
    }
  });
});
