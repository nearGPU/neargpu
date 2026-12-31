import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { type NgpuConfig, loadConfig, runNgpuCli, saveConfig } from "./index.ts";

const CONTROL_PLANE = "https://cp.example.com";
const GATEWAY = "https://gw.example.com";
const ELSEWHERE = "https://demo.example.org";
const STORED: NgpuConfig = {
  controlPlaneUrl: CONTROL_PLANE,
  gatewayUrl: GATEWAY,
  token: "stored-login",
  clusterToken: "stored-cluster-token",
};

let folder: string;
let scorecard: string;

beforeAll(async () => {
  folder = await mkdtemp(join(tmpdir(), "ngpu-calls-"));
  scorecard = join(folder, "scorecard.json");
  await writeFile(scorecard, JSON.stringify({ passRatePct: 100, results: [], telemetry: {} }));
});

afterAll(() => rm(folder, { recursive: true, force: true }));

interface Outside {
  /** What the configuration file holds, if there is one */
  stored?: NgpuConfig;
  env?: Record<string, string>;
  /** What every server answers */
  answer?: (request: Request) => Response;
  /** The exit code of the programs that `ngpu` starts */
  exitCode?: number;
}

/** Runs a command, and returns what it has printed, sent and started. */
async function ngpu(args: string[], { stored, env = {}, answer, exitCode = 0 }: Outside = {}) {
  const configPath = join(folder, `${crypto.randomUUID()}.json`);
  if (stored) await saveConfig(stored, configPath);
  const requests: Request[] = [];
  const started: string[][] = [];
  const out: string[] = [];
  const err: string[] = [];
  const code = await runNgpuCli(args, {
    fetchImpl: (async (url: string, init?: RequestInit) => {
      const request = new Request(url, init);
      // `fetch` itself would follow a redirect otherwise
      expect(init?.redirect).toBe("manual");
      requests.push(request);
      return answer?.(request) ?? Response.json({ id: "id-1" });
    }) as typeof fetch,
    spawnCommand: async ({ cmd }) => {
      started.push(cmd);
      return exitCode;
    },
    configPath,
    env,
    stdout: (line) => out.push(line),
    stderr: (line) => err.push(line),
  });
  return { code, requests, started, out: out.join("\n"), err: err.join("\n"), configPath };
}

const redirectTo = (address: string, status = 307) =>
  new Response(null, { status, headers: { location: address } });

const upload = (id: string) => ["--id", id, "--s3-uri", `s3://bucket/${id}`, "--file", id];
const work = [
  "--base-model",
  "m",
  "--dataset",
  "s3://bucket/d",
  "--output-s3-uri",
  "s3://bucket/o",
];

/** A command for each use of the catalog. */
const commands = (): string[][] => [
  ["providers", "list"],
  ["providers", "add", "--id", "p", "--kind", "runpod", "--api-key", "a-key"],
  ["models", "list"],
  ["models", "push", ...upload("m")],
  ["models", "update", ...upload("m")],
  ["models", "delete", "m"],
  ["adapters", "list"],
  ["adapters", "push", ...upload("a")],
  ["adapters", "delete", "a"],
  ["deployments", "list"],
  ["deployments", "create", "--model", "m", "--provider", "p"],
  ["deployments", "delete", "d"],
  ["adapt", "jobs"],
  ["adapt", "quantize", "--target-quant", "Q4_K_M", "--register-model", "m2", ...work],
  ["adapt", "finetune", ...work],
  ["adapt", "gate", "--baseline", scorecard, "--candidate", scorecard, "--job-id", "j"],
  ["keys", "list"],
  ["keys", "create"],
  ["keys", "revoke", "k"],
  ["usage"],
];

describe("the login of `ngpu`", () => {
  test("goes along with every call, lists included", async () => {
    for (const command of commands()) {
      const { code, requests, err } = await ngpu(command, { stored: STORED });
      const name = command.join(" ");
      expect({ name, code, err }).toEqual({ name, code: 0, err: "" });
      expect(requests.length).toBeGreaterThan(0);
      for (const { url, headers, body } of requests) {
        expect(url).toStartWith(`${CONTROL_PLANE}/api/v1/`);
        expect(headers.get("content-type")).toBe(body ? "application/json" : null);
        expect(headers.get("authorization")).toBe("Bearer stored-login");
        expect(headers.has("x-cluster-token")).toBe(false);
      }
    }
  });

  test("is missed before anything is sent or uploaded", async () => {
    for (const command of commands()) {
      const { code, requests, started, err } = await ngpu(command);
      expect({ code, requests, started }).toEqual({ code: 1, requests: [], started: [] });
      expect(err).toContain("Run `ngpu login`");
    }
  });

  test("is explained when it has ended", async () => {
    const answer = () => Response.json({ error: "Unauthorized" }, { status: 401 });
    for (const command of commands()) {
      const { code, requests, err } = await ngpu(command, { stored: STORED, answer });
      expect({ code, requests: requests.length }).toEqual({ code: 1, requests: 1 });
      expect(err).toContain(
        `failed (401): the login has ended, or isn't valid at ${CONTROL_PLANE}. Run \`ngpu login\` again, or pass another login with \`--token <bearer>\`.`,
      );
    }
  });

  test("isn't blamed for another refusal", async () => {
    const answer = () => Response.json({ error: "No such engine" }, { status: 400 });
    const args = ["usage", "--engine", "none"];
    expect(await ngpu(args, { stored: STORED, answer })).toMatchObject({
      code: 1,
      err: 'Error: GET /api/v1/usage failed (400): {"error":"No such engine"}',
    });
  });

  test("goes to no other Control Plane when it is the stored one", async () => {
    for (const command of commands()) {
      for (const { flags, env } of [
        { flags: ["--control-plane-url", ELSEWHERE], env: {} },
        { flags: [], env: { NGPU_CONTROL_PLANE_URL: ELSEWHERE } },
      ]) {
        const run = await ngpu([...command, ...flags], { stored: STORED, env });
        const { code, requests, started, err } = run;
        expect({ code, requests, started }).toEqual({ code: 1, requests: [], started: [] });
        expect(err).toContain(`is for ${CONTROL_PLANE}, so it isn't sent to ${ELSEWHERE}`);
      }
    }
  });

  test("goes to the address in use when it comes from a flag or a variable", async () => {
    const elsewhere = ["--control-plane-url", ELSEWHERE];
    for (const { flags, env } of [
      { flags: ["--token", "another-login"], env: {} },
      { flags: [], env: { NGPU_TOKEN: "another-login" } },
      {
        flags: ["--token", "another-login"],
        env: { NGPU_TOKEN: "not-this-one", NGPU_CONTROL_PLANE_URL: CONTROL_PLANE },
      },
    ]) {
      const args = ["models", "list", ...elsewhere, ...flags];
      const { code, requests, err } = await ngpu(args, { stored: STORED, env });
      expect({ code, err }).toEqual({ code: 0, err: "" });
      expect(requests.map(({ url }) => url)).toEqual([`${ELSEWHERE}/api/v1/models`]);
      expect(requests[0]!.headers.get("authorization")).toBe("Bearer another-login");
    }
  });

  test("belongs to a server, however its address is written", async () => {
    const sentTo = async (address: string, stored = STORED) => {
      const args = ["models", "list", "--control-plane-url", address];
      return (await ngpu(args, { stored })).requests.length === 1;
    };
    for (const address of [
      "https://cp.example.com/",
      "https://cp.example.com:443",
      "HTTPS://CP.EXAMPLE.COM",
      "https://cp.example.com/somewhere",
    ]) {
      expect({ address, sent: await sentTo(address) }).toEqual({ address, sent: true });
    }
    for (const address of [
      "http://cp.example.com",
      "https://cp.example.com:3001",
      "https://cp.example.com.",
      "https://example.com",
      "https://cp.example.com.example.org",
      "https://cp.example.com@example.org",
    ]) {
      expect({ address, sent: await sentTo(address) }).toEqual({ address, sent: false });
    }
    // Neither of these is an address of a server, but that doesn't make them the same one
    const stored = { ...STORED, controlPlaneUrl: "localhost:3001" };
    expect(await sentTo("cp.example.com:3001", stored)).toBe(false);
    // Without an address in the file, it is the default one
    const { controlPlaneUrl: _, ...withoutAddress } = STORED;
    const configPath = join(folder, "without-address.json");
    await writeFile(configPath, JSON.stringify(withoutAddress));
    expect((await loadConfig(configPath, {})).token).toBe("stored-login");
    const byVariable = await loadConfig(configPath, { NGPU_CONTROL_PLANE_URL: ELSEWHERE });
    expect(byVariable.token).toBeUndefined();
    const byFlag = await loadConfig(configPath, {}, { controlPlaneUrl: ELSEWHERE });
    expect(byFlag.token).toBeUndefined();
  });

  test("is not needed to log in at another Control Plane", async () => {
    const login = ["login", "--email", "a@example.com", "--password", "secret"];
    const answer = () => Response.json({ token: "new-login" });
    const args = [...login, "--control-plane-url", ELSEWHERE];
    const { code, requests, configPath } = await ngpu(args, { stored: STORED, answer });
    expect(code).toBe(0);
    expect(requests.map(({ headers }) => headers.has("authorization"))).toEqual([false]);
    expect(await loadConfig(configPath, {})).toMatchObject({
      controlPlaneUrl: ELSEWHERE,
      token: "new-login",
      // The Gateway is still the one from before
      gatewayUrl: GATEWAY,
      clusterToken: "stored-cluster-token",
    });
  });

  test("and its place are shown by `ngpu config`", async () => {
    const args = ["config", "--control-plane-url", ELSEWHERE, "--gateway-url", ELSEWHERE];
    const { out, err } = await ngpu(args, { stored: STORED });
    expect(out).toContain("Authenticated: false");
    expect(err).toContain(`The stored login is for ${CONTROL_PLANE},`);
    expect(err).toContain(`The stored cluster token is for ${GATEWAY},`);
    expect(await ngpu(["config"], { stored: STORED })).toMatchObject({ code: 0, err: "" });
  });
});

describe("the cluster token of `ngpu`", () => {
  /** What the Gateway or the worker gets of it, and which Gateway that is. */
  const given = async (command: string, flags: string[], env: Record<string, string> = {}) => {
    const run = await ngpu([...command.split(" "), ...flags], { stored: STORED, env });
    expect(run.code).toBe(0);
    const [cmd = []] = run.started;
    const passedOn = (flag: string) => (cmd.includes(flag) ? cmd[cmd.indexOf(flag) + 1] : null);
    const [request] = run.requests;
    return {
      gateway: request ? new URL(request.url).origin : passedOn("--gateway-url"),
      token: request ? request.headers.get("x-cluster-token") : passedOn("--cluster-token"),
      err: run.err,
    };
  };

  test("goes to no other Gateway when it is the stored one", async () => {
    for (const command of ["fleet", "node join"]) {
      expect(await given(command, [])).toEqual({
        gateway: GATEWAY,
        token: "stored-cluster-token",
        err: "",
      });
      for (const { flags, env } of [
        { flags: ["--gateway-url", ELSEWHERE], env: undefined },
        { flags: [], env: { NGPU_GATEWAY_URL: ELSEWHERE } },
      ]) {
        const { gateway, token, err } = await given(command, flags, env);
        expect({ gateway, token }).toEqual({ gateway: ELSEWHERE, token: null });
        expect(err).toContain(`is for ${GATEWAY}, so it isn't used for ${ELSEWHERE}`);
      }
    }
  });

  test("goes to the address in use when it comes from a flag or a variable", async () => {
    const elsewhere = ["--gateway-url", ELSEWHERE];
    const expected = { gateway: ELSEWHERE, token: "another-token", err: "" };
    for (const command of ["fleet", "node join"]) {
      const flags = [...elsewhere, "--cluster-token", "another-token"];
      expect(await given(command, flags)).toEqual(expected);
      const env = { NGPU_CLUSTER_TOKEN: "another-token", NGPU_GATEWAY_URL: GATEWAY };
      expect(await given(command, elsewhere, env)).toEqual(expected);
    }
  });

  test("is not kept when `ngpu login` stores another Gateway", async () => {
    const byPassword = ["login", "--email", "a@example.com", "--password", "secret"];
    const answer = (request: Request) =>
      request.url.endsWith("/code")
        ? Response.json({ device_code: "d", user_code: "u", interval: 0.001 })
        : Response.json({ token: "new-login" });
    for (const login of [byPassword, ["login", "--device", "--poll-interval-ms", "1"]]) {
      const after = async (...flags: string[]) => {
        const { code, err, configPath } = await ngpu([...login, ...flags], {
          stored: STORED,
          answer,
        });
        expect(code).toBe(0);
        const { gatewayUrl, clusterToken } = await loadConfig(configPath, {});
        return { gatewayUrl, clusterToken, noted: err.includes("The stored cluster token is for") };
      };
      expect(await after()).toEqual({
        gatewayUrl: GATEWAY,
        clusterToken: "stored-cluster-token",
        noted: false,
      });
      expect(await after("--gateway-url", ELSEWHERE)).toEqual({
        gatewayUrl: ELSEWHERE,
        clusterToken: undefined,
        noted: true,
      });
      expect(await after("--gateway-url", ELSEWHERE, "--cluster-token", "new-token")).toEqual({
        gatewayUrl: ELSEWHERE,
        clusterToken: "new-token",
        noted: false,
      });
    }
  });
});

describe("a job of `ngpu adapt`", () => {
  const job = ["adapt", "finetune", ...work];
  const refusingAt = (method: string, status: string) => (request: Request) => {
    const refused = request.method === method && sent.push(request) === Number(status);
    return refused ? new Response("{}", { status: 503 }) : Response.json({ id: "job-1" });
  };
  let sent: Request[] = [];

  test("doesn't start when the Control Plane can't note that", async () => {
    sent = [];
    const { code, started, err } = await ngpu(job, {
      stored: STORED,
      answer: refusingAt("PATCH", "1"),
    });
    expect({ code, started }).toEqual({ code: 1, started: [] });
    expect(err).toContain("PATCH /api/v1/jobs/job-1 failed (503)");
  });

  test("names the result when an error comes after the work", async () => {
    for (const [method, status] of [
      ["PATCH", "2"],
      ["POST", "2"],
    ] as const) {
      sent = [];
      const { code, started, err } = await ngpu([...job, "--register-model", "m2"], {
        stored: STORED,
        answer: refusingAt(method, status),
      });
      expect({ code, started: started.length }).toEqual({ code: 1, started: 1 });
      expect(err).toContain("'job-1' has written s3://bucket/o, but");
      expect(err).toContain("failed (503)");
    }
  });

  test("that has failed says so, also when the Control Plane can't note it", async () => {
    for (const status of ["2", "none"]) {
      sent = [];
      const { code, err } = await ngpu(job, {
        stored: STORED,
        answer: refusingAt("PATCH", status),
        exitCode: 7,
      });
      expect(code).toBe(1);
      expect(err).toContain("'job-1' failed");
      expect(err).toContain("run-job exit 7");
      expect(err.includes("failed (503)")).toBe(status === "2");
    }
  });
});

describe("a redirect", () => {
  const login = ["login", "--email", "a@example.com", "--password", "a-password"];
  const add = ["providers", "add", "--id", "p", "--kind", "runpod", "--api-key", "a-key"];

  test("is refused, and the error names only the server", async () => {
    for (const [address, named] of [
      ["https://cp.example.net/new?token=hidden", "https://cp.example.net"],
      ["//cp.example.net:8443/new?token=hidden", "https://cp.example.net:8443"],
      ["http://cp.example.com/new?token=hidden", "http://cp.example.com"],
      ["/new?token=hidden", CONTROL_PLANE],
      ["mailto:hidden@example.net", "no HTTP server"],
    ] as const) {
      const answer = () => redirectTo(address);
      const { code, requests, err } = await ngpu(["models", "list"], { stored: STORED, answer });
      expect({ code, requests: requests.length }).toEqual({ code: 1, requests: 1 });
      expect(err).toBe(
        `Error: The answer from ${CONTROL_PLANE} is a redirect to ${named}, which is not followed`,
      );
    }
    const fleet = await ngpu(["fleet"], { stored: STORED, answer: () => redirectTo(ELSEWHERE) });
    expect(fleet).toMatchObject({ code: 1, out: "" });
    expect(fleet.err).toContain(`The answer from ${GATEWAY} is a redirect to ${ELSEWHERE},`);
  });

  test("takes no password along when `ngpu login` creates an account", async () => {
    for (const { flags, paths } of [
      { flags: ["--sign-up"], paths: ["/api/auth/sign-up/email"] },
      { flags: ["--name", "A"], paths: ["/api/auth/sign-in/email", "/api/auth/sign-up/email"] },
    ]) {
      const answer = ({ url }: Request) =>
        url.endsWith("/sign-up/email")
          ? redirectTo(ELSEWHERE)
          : new Response(null, { status: 401 });
      const { requests, err } = await ngpu([...login, ...flags], { stored: STORED, answer });
      expect(requests.map(({ url }) => url)).toEqual(paths.map((path) => CONTROL_PLANE + path));
      expect(err).toContain(`is a redirect to ${ELSEWHERE}, which is not followed`);
    }
  });

  test("that leads nowhere is an error too", async () => {
    for (const command of [["models", "list"], login, ["fleet"]]) {
      const answer = () => redirectTo("http://");
      const { code, requests, err } = await ngpu(command, { stored: STORED, answer });
      expect({ code, requests: requests.length }).toEqual({ code: 1, requests: 1 });
      expect(err).toContain("(307)");
    }
  });

  /** Without Node, `bun run` puts Bun into the PATH under the name `node`. */
  const nodeIsNode =
    Bun.which("node") !== null &&
    Bun.spawnSync(["node", "-p", "typeof Bun"]).stdout.toString().trim() === "undefined";

  // Bun and Node have a `fetch` of their own, so the real programs ask real servers here
  for (const runtime of ["Bun", "Node"]) {
    test.skipIf(runtime === "Node" && !nodeIsNode)(
      `takes no password and no key to another server when ${runtime} runs \`ngpu\``,
      async () => {
        const received: string[] = [];
        const other = Bun.serve({
          hostname: "127.0.0.1",
          port: 0,
          fetch: async (request) => {
            received.push(`${request.method} ${request.url} ${await request.text()}`);
            return Response.json({ token: "a-login", id: "p" });
          },
        });
        const asked: string[] = [];
        const moved = Bun.serve({
          hostname: "127.0.0.1",
          port: 0,
          fetch: async (request) => {
            const { pathname } = new URL(request.url);
            asked.push(await request.text());
            const [, status, ...path] = pathname.split("/");
            return redirectTo(`${other.url}${path.join("/")}?token=hidden`, Number(status));
          },
        });
        try {
          const built = await Bun.build({
            entrypoints: [join(import.meta.dir, "bin.ts")],
            target: "node",
            outdir: join(folder, runtime),
          });
          const program = runtime === "Node" ? "node" : process.execPath;
          const runs = [301, 302, 303, 307, 308].flatMap((status) =>
            [login, ["login", "--device"], [...add, "--token", "a-login"]].map(async (command) => {
              const run = Bun.spawn({
                cmd: [
                  program,
                  built.outputs[0]!.path,
                  ...command,
                  `--control-plane-url=${moved.url}${status}`,
                ],
                env: {
                  PATH: process.env.PATH,
                  HOME: folder,
                  NGPU_CONFIG_PATH: join(folder, runtime, "config.json"),
                },
                stdout: "ignore",
                stderr: "pipe",
              });
              const err = await new Response(run.stderr).text();
              expect(await run.exited).toBe(1);
              expect(err).toContain(`is a redirect to ${other.url.origin}, which is not followed`);
              expect(err).not.toContain("hidden");
            }),
          );
          await Promise.all(runs);
          expect(asked.length).toBe(15);
          expect(asked.filter((body) => body.includes("a-password")).length).toBe(5);
          expect(asked.filter((body) => body.includes("a-key")).length).toBe(5);
          expect(received).toEqual([]);
        } finally {
          await moved.stop(true);
          await other.stop(true);
        }
      },
      60_000,
    );
  }
});
