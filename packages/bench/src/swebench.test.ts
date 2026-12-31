import { describe, expect, test } from "bun:test";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  execCommand,
  gradeSweBenchWithDocker,
  parseSweBenchDatasetJsonl,
  runBenchmark,
} from "./index.ts";

describe("@neargpu/bench SWE-bench runner, Docker grader, and telemetry scorecards", () => {
  test("parses SWE-bench JSONL rows with --limit, --instance, and stringified FAIL_TO_PASS arrays", () => {
    const jsonl = [
      JSON.stringify({
        instance_id: "tokio-rs__tokio-101",
        repo: "tokio-rs/tokio",
        base_commit: "abc111",
        problem_statement: "Fix channel wake race",
        FAIL_TO_PASS: '["tests::wake_on_drop"]',
        PASS_TO_PASS: ["tests::send_basic"],
        language: "rust",
      }),
      JSON.stringify({
        instance_id: "tokio-rs__tokio-102",
        repo: "tokio-rs/tokio",
        base_commit: "abc222",
        problem_statement: "Fix timer wheel overflow",
        FAIL_TO_PASS: '["tests::timer_wrap"]',
        language: "rust",
      }),
      JSON.stringify({
        instance_id: "django__django-999",
        repo: "django/django",
        base_commit: "def333",
        problem_statement: "Fix queryset union",
      }),
    ].join("\n");

    const limited = parseSweBenchDatasetJsonl(jsonl, {
      limit: 2,
      repoCacheDir: "/tmp/sweb-repos",
    });
    expect(limited.length).toBe(2);
    expect(limited[0]?.instanceId).toBe("tokio-rs__tokio-101");
    expect(limited[0]?.language).toBe("rust");
    expect(limited[0]?.failToPass).toEqual(["tests::wake_on_drop"]);
    expect(limited[0]?.passToPass).toEqual(["tests::send_basic"]);
    expect(limited[0]?.repoSourcePath).toBe("/tmp/sweb-repos/tokio-rs__tokio");

    const single = parseSweBenchDatasetJsonl(jsonl, {
      instanceIds: ["django__django-999"],
    });
    expect(single.length).toBe(1);
    expect(single[0]?.instanceId).toBe("django__django-999");
  });

  test("gradeSweBenchWithDocker invokes `docker run --network none` and classifies apply_failed, test_failed, and resolved", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "neargpu-mock-docker-"));
    const mockDocker = join(tmp, "mock-docker.sh");
    const argsLog = join(tmp, "docker-args.txt");

    await writeFile(
      mockDocker,
      [
        "#!/usr/bin/env bash",
        `printf '%s\\n' "$@" > "${argsLog}"`,
        'if [ "$MOCK_DOCKER_MODE" = "apply_fail" ]; then exit 42; fi',
        'if [ "$MOCK_DOCKER_MODE" = "marker_fail" ]; then echo "test tests::wake_on_drop ... FAILED"; exit 0; fi',
        'echo "test tests::wake_on_drop ... ok"',
        "exit 0",
        "",
      ].join("\n"),
      "utf8",
    );
    await chmod(mockDocker, 0o755);

    const task = {
      instanceId: "tokio-rs__tokio-101",
      language: "rust" as const,
      problemStatement: "Fix channel wake race",
      testPatch: "diff --git a/tests/t.rs b/tests/t.rs\n",
      failToPass: ["tests::wake_on_drop"],
      passToPass: ["tests::send_basic"],
      dockerImage: "sweb.eval.arm64.tokio-rs__tokio-101:latest",
    };

    try {
      // 1. Resolved run + verify `--network none` was passed
      process.env.MOCK_DOCKER_MODE = "ok";
      const okRes = await gradeSweBenchWithDocker(
        task,
        "diff --git a/src/lib.rs b/src/lib.rs\n",
        120,
        2,
        { dockerBin: mockDocker },
      );
      expect(okRes.status).toBe("resolved");
      expect(okRes.resolved).toBe(true);
      const loggedArgs = await readFile(argsLog, "utf8");
      expect(loggedArgs).toContain("--network\nnone");
      expect(loggedArgs).toContain("sweb.eval.arm64.tokio-rs__tokio-101:latest");

      // 2. Patch application failure (exit 42)
      process.env.MOCK_DOCKER_MODE = "apply_fail";
      const applyFail = await gradeSweBenchWithDocker(
        task,
        "diff --git a/src/lib.rs b/src/lib.rs\n",
        80,
        1,
        { dockerBin: mockDocker },
      );
      expect(applyFail.status).toBe("apply_failed");
      expect(applyFail.resolved).toBe(false);

      // 3. Explicit FAIL_TO_PASS marker failure
      process.env.MOCK_DOCKER_MODE = "marker_fail";
      const markerFail = await gradeSweBenchWithDocker(
        task,
        "diff --git a/src/lib.rs b/src/lib.rs\n",
        90,
        1,
        { dockerBin: mockDocker },
      );
      expect(markerFail.status).toBe("test_failed");
      expect(markerFail.resolved).toBe(false);
    } finally {
      delete process.env.MOCK_DOCKER_MODE;
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("runBenchmark executes SWE-bench slice, writes predictions.jsonl, and joins Control Plane streaming usage into scorecard", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "neargpu-sweb-run-"));
    const repoDir = join(tmp, "sample-repo");
    const datasetPath = join(tmp, "swebench-sample.jsonl");
    const outDir = join(tmp, "out");
    const mockDocker = join(tmp, "mock-docker-pass.sh");

    await writeFile(
      mockDocker,
      "#!/usr/bin/env bash\necho 'test fix_add ... ok'\nexit 0\n",
      "utf8",
    );
    await chmod(mockDocker, 0o755);

    // Create a local git repo acting as cached SWE-bench repository at base_commit
    await Bun.$`mkdir -p ${repoDir}`.quiet();
    await writeFile(
      join(repoDir, "math.ts"),
      "export const add = (a: number, b: number) => a - b;\n",
      "utf8",
    );
    await execCommand(["git", "init", "-q", "-b", "main"], { cwd: repoDir });
    await execCommand(["git", "add", "-A"], { cwd: repoDir });
    await execCommand(
      [
        "git",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@local",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        "init",
      ],
      { cwd: repoDir },
    );
    const rev = (await execCommand(["git", "rev-parse", "HEAD"], { cwd: repoDir })).stdout.trim();

    await writeFile(
      datasetPath,
      [
        JSON.stringify({
          instance_id: "sample__math-001",
          repo: "sample/math",
          repo_source_path: repoDir,
          base_commit: rev,
          problem_statement: "Fix add in math.ts so it adds a + b.",
          FAIL_TO_PASS: ["fix_add"],
        }),
        JSON.stringify({
          instance_id: "sample__math-002",
          repo: "sample/math",
          repo_source_path: repoDir,
          base_commit: rev,
          problem_statement: "Second task excluded by --limit 1",
        }),
      ].join("\n"),
      "utf8",
    );

    // Mock Control Plane issuing scoped key + serving filtered GET /api/v1/usage?apiKeyId=...
    const cpServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/api/auth/sign-up/email") {
          return Response.json(
            { token: "sess-tok-1" },
            { headers: { "set-auth-token": "sess-tok-1" } },
          );
        }
        if (url.pathname === "/api/v1/keys") {
          return Response.json(
            { id: "key-bench-uuid-99", rawKey: "ngpu_sk_bench_scoped_99" },
            { status: 201 },
          );
        }
        if (url.pathname === "/api/v1/models") {
          return Response.json({ models: [] });
        }
        if (url.pathname === "/api/v1/usage") {
          expect(url.searchParams.get("apiKeyId")).toBe("key-bench-uuid-99");
          return Response.json({
            usage: [
              {
                apiKeyId: "key-bench-uuid-99",
                modelId: "qwen-coder",
                promptTokens: 420,
                completionTokens: 65,
                ttftMs: 110,
                coldStartMs: 950,
                totalLatencyMs: 1300,
              },
              {
                apiKeyId: "key-bench-uuid-99",
                modelId: "qwen-coder",
                promptTokens: 510,
                completionTokens: 20,
                ttftMs: 70,
                coldStartMs: 0,
                totalLatencyMs: 240,
              },
            ],
          });
        }
        return new Response("Not Found", { status: 404 });
      },
    });

    // Mock Gateway streaming tool call edit_file -> done
    let gwTurn = 0;
    const gwServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        expect(req.headers.get("authorization")).toBe("Bearer ngpu_sk_bench_scoped_99");
        gwTurn += 1;
        if (gwTurn === 1) {
          const args = JSON.stringify({
            path: "math.ts",
            target: "a - b",
            replacement: "a + b",
          });
          const sse = [
            `data: ${JSON.stringify({
              choices: [
                {
                  delta: {
                    tool_calls: [
                      {
                        index: 0,
                        id: "call_1",
                        function: { name: "edit_file", arguments: args },
                      },
                    ],
                  },
                },
              ],
            })}\n\n`,
            "data: [DONE]\n\n",
          ].join("");
          return new Response(sse, {
            headers: { "Content-Type": "text/event-stream" },
          });
        }
        const sse = [
          `data: ${JSON.stringify({ choices: [{ delta: { content: "Fixed." } }] })}\n\n`,
          "data: [DONE]\n\n",
        ].join("");
        return new Response(sse, {
          headers: { "Content-Type": "text/event-stream" },
        });
      },
    });

    try {
      const output = await runBenchmark({
        suite: "swebench",
        harness: "agent-loop",
        modelId: "qwen-coder",
        gatewayUrl: `http://127.0.0.1:${gwServer.port}`,
        controlPlaneUrl: `http://127.0.0.1:${cpServer.port}`,
        datasetPath,
        limit: 1,
        dockerEval: true,
        dockerOptions: { dockerBin: mockDocker },
        outputDir: outDir,
        usageFlushDelayMs: 10,
      });

      expect(output.scorecard.totalTasks).toBe(1);
      expect(output.scorecard.resolvedTasks).toBe(1);
      expect(output.scorecard.passRatePct).toBe(100);
      expect(output.scorecard.telemetry.promptTokens).toBe(930);
      expect(output.scorecard.telemetry.completionTokens).toBe(85);
      expect(output.scorecard.telemetry.avgTtftMs).toBe(90);
      expect(output.scorecard.telemetry.maxColdStartMs).toBe(950);

      const predLines = (await readFile(output.predictionsPath, "utf8")).trim().split("\n");
      expect(predLines.length).toBe(1);
      const pred = JSON.parse(predLines[0]!) as {
        instance_id: string;
        model_name_or_path: string;
        model_patch: string;
      };
      expect(pred.instance_id).toBe("sample__math-001");
      expect(pred.model_name_or_path).toBe("agent-loop/qwen-coder");
      expect(pred.model_patch).toContain("+export const add = (a: number, b: number) => a + b;");

      const md = await readFile(output.scorecardMdPath, "utf8");
      expect(md).toContain("100.00%");
      expect(md).toContain("930");
    } finally {
      gwServer.stop(true);
      cpServer.stop(true);
      await rm(tmp, { recursive: true, force: true });
    }
  });

  test("runBenchmark --provider pins scoped API key, qualifies model@provider for manual keys, and attributes providerId in scorecard", async () => {
    const tmp = await mkdtemp(join(tmpdir(), "neargpu-bench-prov-"));
    const outScoped = join(tmp, "out-scoped");
    const outManual = join(tmp, "out-manual");

    const keyBodiesSeen: Array<Record<string, unknown>> = [];
    const gwModelsSeen: string[] = [];

    const cpServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        const url = new URL(req.url);
        if (url.pathname === "/api/auth/sign-up/email") {
          return Response.json(
            { token: "sess-prov" },
            { headers: { "set-auth-token": "sess-prov" } },
          );
        }
        if (url.pathname === "/api/v1/keys") {
          const parsed = (await req.json()) as Record<string, unknown>;
          keyBodiesSeen.push(parsed);
          return Response.json(
            {
              id: "key-prov-uuid-1",
              providerId: parsed.providerId ?? null,
              rawKey: "ngpu_sk_bench_pinned_1",
            },
            { status: 201 },
          );
        }
        if (url.pathname === "/api/v1/models") {
          return Response.json({ models: [] });
        }
        if (url.pathname === "/api/v1/usage") {
          return Response.json({
            usage: [
              {
                apiKeyId: "key-prov-uuid-1",
                modelId: "qwen-coder",
                promptTokens: 120,
                completionTokens: 30,
                ttftMs: 55,
                coldStartMs: 0,
                totalLatencyMs: 140,
              },
            ],
          });
        }
        return new Response("Not Found", { status: 404 });
      },
    });

    const gwServer = Bun.serve({
      port: 0,
      hostname: "127.0.0.1",
      async fetch(req) {
        const body = (await req.json()) as { model?: string };
        gwModelsSeen.push(String(body.model ?? ""));
        const sse = [
          `data: ${JSON.stringify({ choices: [{ delta: { content: "No patch." } }] })}\n\n`,
          "data: [DONE]\n\n",
        ].join("");
        return new Response(sse, {
          headers: { "Content-Type": "text/event-stream" },
        });
      },
    });

    try {
      // 1. Auto-provisioned scoped key pins `providerId` on POST /api/v1/keys and sends bare `qwen-coder`
      const scopedOut = await runBenchmark({
        suite: "local-polyglot",
        harness: "agent-loop",
        modelId: "qwen-coder",
        providerId: "mac-studio",
        gatewayUrl: `http://127.0.0.1:${gwServer.port}`,
        controlPlaneUrl: `http://127.0.0.1:${cpServer.port}`,
        limit: 1,
        outputDir: outScoped,
        usageFlushDelayMs: 5,
      });

      expect(keyBodiesSeen.length).toBe(1);
      expect(keyBodiesSeen[0]?.allowedModels).toEqual(["qwen-coder"]);
      expect(keyBodiesSeen[0]?.providerId).toBe("mac-studio");
      expect(gwModelsSeen[0]).toBe("qwen-coder");
      expect(scopedOut.scorecard.modelId).toBe("qwen-coder");
      expect(scopedOut.scorecard.providerId).toBe("mac-studio");
      expect(scopedOut.predictions[0]?.model_name_or_path).toBe("agent-loop/qwen-coder@mac-studio");
      const scopedMd = await readFile(scopedOut.scorecardMdPath, "utf8");
      expect(scopedMd).toContain("- **Provider:** `mac-studio`");

      // 2. Manual `--api-key` + `--provider` qualifies `qwen-coder@local-aws-emulator` on wire
      const manualOut = await runBenchmark({
        suite: "local-polyglot",
        harness: "agent-loop",
        modelId: "qwen-coder",
        providerId: "local-aws-emulator",
        apiKey: "ngpu_sk_manual_existing",
        token: "a-login",
        gatewayUrl: `http://127.0.0.1:${gwServer.port}`,
        controlPlaneUrl: `http://127.0.0.1:${cpServer.port}`,
        limit: 1,
        outputDir: outManual,
        usageFlushDelayMs: 5,
      });

      expect(keyBodiesSeen.length).toBe(1); // no new key created
      expect(gwModelsSeen[1]).toBe("qwen-coder@local-aws-emulator");
      expect(manualOut.scorecard.modelId).toBe("qwen-coder");
      expect(manualOut.scorecard.providerId).toBe("local-aws-emulator");
    } finally {
      gwServer.stop(true);
      cpServer.stop(true);
      await rm(tmp, { recursive: true, force: true });
    }
  });
});
