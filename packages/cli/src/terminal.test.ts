import { describe, expect, test } from "bun:test";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runNgpuCli } from "./index.ts";

/** A colour, the same in one character, a new direction, a column of its own and a line of its own. */
const WRITTEN = "x\u001b[31m\u009b31m\u202ey\tz\nModels: 0";
const SHOWN = "xU+001B[31mU+009B31mU+202EyU+0009zU+000AModels: 0";

/** Runs a command with a login against servers that give this answer. */
async function ngpu(command: string, answer: Response | object = {}) {
  const out: string[] = [];
  const err: string[] = [];
  const code = await runNgpuCli(command.split(" "), {
    fetchImpl: (async () =>
      answer instanceof Response ? answer : Response.json(answer)) as unknown as typeof fetch,
    spawnCommand: async () => 0,
    sleepMs: async () => {},
    configPath: join(tmpdir(), "ngpu-terminal-without-config", "config.json"),
    env: { NGPU_TOKEN: "a-login" },
    stdout: (line) => out.push(line),
    stderr: (line) => err.push(line),
  });
  return { code, out: out.join("\n"), err: err.join("\n") };
}

/** A row of a list with the same text in each field. */
const row = (...fields: string[]) => Object.fromEntries(fields.map((field) => [field, WRITTEN]));

describe("what others have written", () => {
  test("is plain text in every list, and stays as it is with --json", async () => {
    const lists: Array<[command: string, answer: object, ...lines: string[]]> = [
      [
        "providers list",
        { providers: [row("id", "kind", "region", "name")] },
        `${SHOWN}\t${SHOWN}\t${SHOWN}\tcreds=false\t${SHOWN}`,
      ],
      [
        "models list",
        { models: [row("id", "engine", "vramRequiredMb", "s3Uri")] },
        `${SHOWN}\t${SHOWN}\t${SHOWN}MiB\t${SHOWN}`,
      ],
      [
        "adapters list",
        { adapters: [row("id", "baseModelId", "defaultScale", "s3Uri")] },
        `${SHOWN}\tbase=${SHOWN}\tscale=${SHOWN}\t${SHOWN}`,
      ],
      [
        "deployments list",
        {
          deployments: [
            {
              ...row("id", "modelId", "providerId", "instanceType", "minReplicas", "maxReplicas"),
              ...row("maxConcurrentPerWorker", "idleTimeoutSec"),
              fallbackProviderIds: [WRITTEN],
              fallbackInstanceTypes: [WRITTEN],
            },
          ],
        },
        `${SHOWN}\tmodel=${SHOWN}\tprovider=${SHOWN}(+${SHOWN})\tinstanceType=${SHOWN}(+${SHOWN})\treplicas=${SHOWN}..${SHOWN}\tmaxConc=${SHOWN}\tidle=${SHOWN}s`,
      ],
      [
        "adapt jobs",
        { jobs: [row("id", "kind", "status", "baseModelId", "outputS3Uri")] },
        `${SHOWN}\t${SHOWN}\tstatus=${SHOWN}\tbase=${SHOWN}\tout=${SHOWN}`,
      ],
      [
        "keys list",
        { keys: [{ ...row("id", "prefix", "providerId", "name"), allowedModels: [WRITTEN] }] },
        `${SHOWN}\t${SHOWN}...\tactive\tmodels=${SHOWN}\tprovider=${SHOWN}\t${SHOWN}`,
      ],
      [
        "fleet",
        {
          workers: [row("workerId", "modelId", "inFlight", "idleMs", "inferenceBaseUrl")],
          standbyNodes: [
            row("nodeId", "hostname", "vramMb", "peerAddr", "rdmaDevice", "activeWorkerId"),
          ],
          cloudMachines: [row("providerInstanceId", "providerId", "state", "modelId", "workerId")],
          failedAttempts: [{ ...row("modelId", "providerId", "reason"), agoMs: 1000 }],
        },
        "Warm workers: 1 | Standby nodes: 1 | Cloud machines: 1",
        `  [worker]  ${SHOWN} model=${SHOWN} inFlight=${SHOWN} idleMs=${SHOWN} url=${SHOWN}`,
        `  [standby] ${SHOWN} host=${SHOWN} vram=${SHOWN}MiB busy=false peer=${SHOWN} rdma=${SHOWN} worker=${SHOWN}`,
        `  [cloud]   ${SHOWN} provider=${SHOWN} state=${SHOWN} model=${SHOWN} worker=${SHOWN}`,
        `  [failed]  model=${SHOWN} provider=${SHOWN} 1s ago: ${SHOWN}`,
      ],
      [
        "usage",
        { usage: [row("engine")] },
        `Events: 1 | Prompt tokens: 0 (cached: 0, 0%) | Completion tokens: 0 | Avg TTFT: n/a | Prompt: n/a | Gen: n/a | Engines: ${SHOWN}`,
      ],
    ];
    for (const [command, answer, ...lines] of lists) {
      expect(await ngpu(command, answer)).toEqual({ code: 0, out: lines.join("\n"), err: "" });
      const { out } = await ngpu(`${command} --json`, answer);
      expect(JSON.parse(out)).toMatchObject(answer);
    }
  });

  test("is plain text in the answer to a command", async () => {
    const key = row("id", "providerId", "rawKey");
    expect((await ngpu("keys create", key)).out).toBe(
      `Created API key (${SHOWN}) [provider=${SHOWN}]:\n${SHOWN}`,
    );
    expect(JSON.parse((await ngpu("keys create --json", key)).out)).toEqual(key);

    const job = "--base-model m --dataset s3://bucket/d --output-s3-uri s3://bucket/o";
    expect((await ngpu(`adapt finetune ${job}`, row("id"))).out).toBe(
      `Completed adaptation job '${SHOWN}' (finetune) -> s3://bucket/o`,
    );
  });

  test("is plain text in an error", async () => {
    // JSON writes some of these characters as `\u001b` or `\n`, but not all of them
    const quoted = String.raw`x\u001b[31mU+009B31mU+202Ey\tz\nModels: 0`;
    const refused = () => Response.json({ error: WRITTEN }, { status: 400 });
    const words = () => new Response(WRITTEN, { status: 502 });
    for (const flag of ["", " --json"]) {
      expect(await ngpu(`providers list${flag}`, refused())).toEqual({
        code: 1,
        out: "",
        err: `Error: GET /api/v1/providers failed (400): {"error":"${quoted}"}`,
      });
      expect(await ngpu(`fleet --gateway-url http://gw.local${flag}`, words())).toEqual({
        code: 1,
        out: "",
        err: `Error: GET http://gw.local/internal/fleet failed (502): {"raw":"${quoted}"}`,
      });
      expect((await ngpu(`login --device${flag}`, refused())).err).toBe(
        `Error: Device code request failed (400): {"error":"${quoted}"}`,
      );
    }
  });

  test("is plain text in the prompt of a login with a browser", async () => {
    const complete = { verification_uri_complete: `https://cp.local/device?user_code=${WRITTEN}` };
    const address = { verification_uri: `https://cp.local/${WRITTEN}` };
    for (const [answer, url] of [
      [complete, `https://cp.local/device?user_code=${SHOWN}`],
      [address, `https://cp.local/${SHOWN}?user_code=${encodeURIComponent(WRITTEN)}`],
    ] as const) {
      const prompt = { device_code: "d", user_code: WRITTEN, ...answer };
      // Each question for the login fails too, which ends the command
      const { err } = await ngpu("login --device --json", { ...prompt, error: "denied" });
      expect(err.split("\n").slice(0, 3)).toEqual([
        "Approve this CLI session in your browser:",
        `  URL:  ${url}`,
        `  Code: ${SHOWN}`,
      ]);
    }
  });

  test("is plain text when it comes from the configuration file", async () => {
    const folder = await mkdtemp(join(tmpdir(), "ngpu-terminal-"));
    try {
      const file = join(folder, "config.json");
      await writeFile(file, JSON.stringify({ gatewayUrl: WRITTEN, clusterToken: "a-token" }));
      expect(await ngpu(`config --config ${file}`)).toEqual({
        code: 0,
        out: `Config: ${file}\nControl Plane: http://127.0.0.1:3001\nGateway: ${SHOWN}\nAuthenticated: true`,
        err: `The stored cluster token is for ${SHOWN}, so it isn't used for ${SHOWN}. Pass \`--cluster-token <secret>\` if that Gateway asks for one.`,
      });
    } finally {
      await rm(folder, { recursive: true, force: true });
    }
  });
});
