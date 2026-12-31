import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { saveConfig } from "../../cli/src/config.ts";
import { runBenchCli } from "./cli.ts";
import type { BenchmarkScorecard } from "./types.ts";
import { execCommand } from "./workspace.ts";

let folder: string;
let stop: Array<() => unknown> = [];

beforeAll(async () => {
  folder = await mkdtemp(join(tmpdir(), "ngpu-bench-login-"));
  const turns = [[{ role: "user", content: "Hello" }]];
  await writeFile(join(folder, "session.json"), JSON.stringify({ turns }));
});

afterEach(async () => {
  await Promise.all(stop.map((server) => server()));
  stop = [];
});

afterAll(() => rm(folder, { recursive: true, force: true }));

function serve(answer: (request: Request) => Response): string {
  const server = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: answer });
  stop.push(() => server.stop(true));
  return server.url.origin;
}

/** A Control Plane that shows its catalog to one login alone, and a Gateway that counts the tasks. */
function installation(login: string, answer?: (path: string) => Response | undefined) {
  const at = { controlPlane: "", gateway: "", calls: [] as string[], tasks: 0 };
  at.controlPlane = serve((request) => {
    const { pathname, searchParams } = new URL(request.url);
    const bearer = request.headers.get("authorization");
    at.calls.push(`${request.method} ${pathname} ${bearer ?? "without a login"}`);
    const special = answer?.(pathname);
    if (special) return special;
    if (pathname === "/api/auth/sign-up/email") return Response.json({ token: login });
    if (bearer !== `Bearer ${login}`) return Response.json({}, { status: 401 });
    if (pathname === "/api/v1/keys") return Response.json({ id: "key-1", rawKey: "ngpu_sk_1" });
    if (pathname === "/api/v1/models") {
      const engineConfig = { contextLength: 65536 };
      return Response.json({ models: [{ id: "qwen", engine: "mlx", engineConfig }] });
    }
    const usage = searchParams.get("apiKeyId") === "key-1" ? [{ promptTokens: 7 }] : [];
    return Response.json({ usage });
  });
  at.gateway = serve(() => {
    at.tasks += 1;
    const reply = JSON.stringify({ choices: [{ delta: { content: "Hello" } }] });
    return new Response(`data: ${reply}\n\ndata: [DONE]\n\n`, {
      headers: { "content-type": "text/event-stream" },
    });
  });
  return at;
}

interface Login {
  flags?: string[];
  env?: Record<string, string>;
  /** What `ngpu login` has stored, and for which Control Plane */
  stored?: { token: string; controlPlaneUrl: string };
}

/** Runs a benchmark with a single request, and returns its scorecard. */
async function bench(
  at: ReturnType<typeof installation>,
  { flags = [], env = {}, stored }: Login = {},
): Promise<BenchmarkScorecard> {
  const run = join(folder, crypto.randomUUID());
  const configPath = join(run, "config.json");
  if (stored) await saveConfig({ ...stored, gatewayUrl: at.gateway }, configPath);
  const options = {
    suite: "session-replay",
    session: join(folder, "session.json"),
    streams: "1",
    model: "qwen",
    "gateway-url": at.gateway,
    "control-plane-url": at.controlPlane,
    "out-dir": run,
  };
  const args = Object.entries(options).map(([name, value]) => `--${name}=${value}`);
  const code = await runBenchCli([...args, ...flags], { NGPU_CONFIG_PATH: configPath, ...env });
  expect(code).toBe(0);
  return JSON.parse(await readFile(join(run, "scorecard.json"), "utf8")) as BenchmarkScorecard;
}

const withKey = ["--api-key", "ngpu_sk_1", "--api-key-id", "key-1"];
const reads = (login: string) => [
  `GET /api/v1/models Bearer ${login}`,
  `GET /api/v1/usage Bearer ${login}`,
  `GET /api/v1/usage Bearer ${login}`,
];

describe("the login of a benchmark", () => {
  test("is that of the account which the run has created", async () => {
    const at = installation("own-login");
    const scorecard = await bench(at, {
      env: { NGPU_TOKEN: "another-login" },
      stored: { token: "stored-login", controlPlaneUrl: at.controlPlane },
    });
    expect(at.calls).toEqual([
      "POST /api/auth/sign-up/email without a login",
      "POST /api/v1/keys Bearer own-login",
      ...reads("own-login"),
    ]);
    expect(scorecard).toMatchObject({ engine: "mlx", telemetry: { promptTokens: 7 } });
  });

  test("comes from a flag, a variable or `ngpu login` when the run gets an API key", async () => {
    for (const { login, flags, env } of [
      { login: "from-flag", flags: ["--token", "from-flag"], env: { NGPU_TOKEN: "from-variable" } },
      { login: "from-variable", flags: [], env: { NGPU_TOKEN: "from-variable" } },
      { login: "stored-login", flags: [], env: {} },
    ]) {
      const at = installation(login);
      const stored = { token: "stored-login", controlPlaneUrl: at.controlPlane };
      const scorecard = await bench(at, { flags: [...withKey, ...flags], env, stored });
      expect(at.calls).toEqual(reads(login));
      expect(at.tasks).toBe(1);
      expect(scorecard).toMatchObject({ engine: "mlx", telemetry: { promptTokens: 7 } });
    }
  });

  test("is missed before the first task, and before anything is sent", async () => {
    const elsewhere = "https://cp.example.com";
    for (const { stored, reason } of [
      { stored: undefined, reason: "Not authenticated" },
      {
        stored: { token: "stored-login", controlPlaneUrl: elsewhere },
        reason: `The stored login is for ${elsewhere}`,
      },
    ]) {
      const at = installation("stored-login");
      const error = await bench(at, { flags: withKey, stored }).catch((err: Error) => err.message);
      expect(error).toContain(reason);
      expect(error).toContain("`ngpu login`");
      expect(error).toContain("`--token <bearer>`");
      expect({ calls: at.calls, tasks: at.tasks }).toEqual({ calls: [], tasks: 0 });
    }
  });

  test("is refused before the first task when it has ended", async () => {
    const at = installation("new-login");
    const flags = [...withKey, "--token", "old-login"];
    const error = await bench(at, { flags }).catch((err: Error) => err.message);
    expect(error).toContain("the login has ended");
    expect(error).toContain("`ngpu login`");
    expect(error).toContain("`--token <bearer>`");
    expect(at.tasks).toBe(0);
  });

  test("has to open the settings and the usage before the first task", async () => {
    for (const path of ["/api/v1/models", "/api/v1/usage"]) {
      const at = installation("a-login", (asked) =>
        asked === path ? new Response(null, { status: 403 }) : undefined,
      );
      const flags = [...withKey, "--token", "a-login"];
      const error = await bench(at, { flags }).catch((err: Error) => err.message);
      expect(error).toContain(`GET ${path} failed (403)`);
      expect(at.tasks).toBe(0);
    }
  });

  test("and the password of a new account go to no other server", async () => {
    const received: string[] = [];
    const other = serve((request) => {
      received.push(request.url);
      return Response.json({ token: "a-login" });
    });
    for (const { path, flags } of [
      { path: "/api/auth/sign-up/email", flags: [] },
      { path: "/api/v1/keys", flags: [] },
      { path: "/api/v1/usage", flags: [...withKey, "--token", "a-login"] },
    ]) {
      const at = installation("a-login", (asked) =>
        asked === path ? Response.redirect(`${other}${path}`, 307) : undefined,
      );
      const error = await bench(at, { flags }).catch((err: Error) => err.message);
      expect(error).toContain(`is a redirect to ${other}, which is not followed`);
      expect({ received, tasks: at.tasks }).toEqual({ received: [], tasks: 0 });
    }
  });

  test("isn't in the environment of the programs that a task starts", async () => {
    const before = { ...process.env };
    Object.assign(process.env, {
      NGPU_TOKEN: "a-login",
      NGPU_CLUSTER_TOKEN: "a-token",
      OTHER: "b",
    });
    try {
      const { stdout } = await execCommand(["env"], { cwd: folder });
      expect(stdout).toContain("OTHER=b");
      expect(stdout).toContain("PATH=");
      expect(stdout).not.toContain("NGPU_TOKEN");
      expect(stdout).not.toContain("NGPU_CLUSTER_TOKEN");
    } finally {
      for (const name of ["NGPU_TOKEN", "NGPU_CLUSTER_TOKEN", "OTHER"]) {
        if (before[name] === undefined) delete process.env[name];
        else process.env[name] = before[name];
      }
    }
  });
});
