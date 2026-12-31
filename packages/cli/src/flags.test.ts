import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { COMMANDS, readCommandLine } from "./flags.ts";
import { runNgpuCli } from "./index.ts";

/** Runs a command with a login. Whatever it sends or starts goes into `done`, one line for each. */
async function ngpu(...args: string[]) {
  const done: string[] = [];
  const out: string[] = [];
  const err: string[] = [];
  const code = await runNgpuCli(args, {
    fetchImpl: (async (url: string, init: RequestInit) => {
      done.push(`${init.method} ${new URL(url).pathname} ${init.body ?? ""}`);
      return Response.json({});
    }) as typeof fetch,
    spawnCommand: async ({ cmd }) => {
      done.push(cmd.join(" "));
      return 0;
    },
    configPath: join(tmpdir(), "ngpu-flags-without-config", "config.json"),
    env: { NGPU_TOKEN: "a-login" },
    stdout: (line) => out.push(line),
    stderr: (line) => err.push(line),
  });
  return { code, done, out: out.join("\n"), err: err.join("\n") };
}

/** The error of a command that has done nothing. */
async function refusal(...args: string[]) {
  const { code, done, out, err } = await ngpu(...args);
  expect([args, code, done, out]).toEqual([args, 1, [], ""]);
  return err;
}

const EVERYWHERE =
  "--json, --config, --control-plane-url, --gateway-url, --token, --cluster-token, --help";

describe("a command that `ngpu` doesn't understand", () => {
  test("is refused for a flag that it doesn't have, and the error lists those that it has", async () => {
    const flags = `Its flags: --name, --models, --provider, --provider-id, --org, ${EVERYWHERE}`;
    for (const [flag, ...value] of [
      ["--modles", "qwen"], // mistyped
      ["--model", "qwen"], // the flag of another command
      ["--extra-arg", "--json"],
      ["--once"],
      ["--constructor", "qwen"], // every object in JavaScript has one
      ["-models", "qwen"],
      ["-xname", "qwen"],
    ] as const) {
      expect(await refusal("keys", "create", "--name", "teammate", flag, ...value)).toBe(
        `Error: \`ngpu keys create\` has no flag ${flag}. ${flags}`,
      );
    }
    expect(await refusal("fleet", "--limit", "5")).toBe(
      `Error: \`ngpu fleet\` has no flag --limit. Its flags: ${EVERYWHERE}`,
    );
    expect(await refusal("--version")).toBe(
      `Error: \`ngpu\` has no flag --version. Its flags: ${EVERYWHERE}`,
    );
  });

  test("is refused for the flags of the other kind of job", async () => {
    const job = ["--base-model", "m", "--dataset", "s3://b/d", "--output-s3-uri", "s3://b/o"];
    for (const [kind, ...flag] of [
      ["quantize", "--epochs", "2"],
      ["quantize", "--learning-rate", "0.1"],
      ["finetune", "--target-quant", "Q4_K_M"],
      ["finetune", "--chunks", "8"],
      ["finetune", "--allow-requantize"],
    ] as const) {
      expect(await refusal("adapt", kind, ...job, ...flag)).toStartWith(
        `Error: \`ngpu adapt ${kind}\` has no flag ${flag[0]}. Its flags: --id, --base-model, `,
      );
    }
  });

  test("doesn't show the value of a mistyped flag, which can be a password", async () => {
    for (const password of [["--pasword=hunter2"], ["--pasword", "hunter2"]]) {
      const err = await refusal("login", "--email", "a@example.com", ...password);
      expect(err).toStartWith("Error: `ngpu login` has no flag --pasword. ");
      expect(err).not.toContain("hunter2");
    }
  });

  test("is refused for a flag without a value", async () => {
    for (const models of [
      ["--models", ""],
      ["--models", " , "],
      ["--models="],
      ["--models"],
      ["--models", "--name", "teammate"],
      ["--models", "--name=teammate"],
    ]) {
      expect(await refusal("keys", "create", ...models)).toBe("Error: --models needs a value");
    }
    expect(await refusal("keys", "create", "--name", " ")).toBe("Error: --name needs a value");
    expect(await refusal("fleet", "--gateway-url", "")).toBe("Error: --gateway-url needs a value");
    for (const word of [["--extra-arg"], ["--extra-arg", ""]]) {
      const err = await refusal("models", "update", "qwen", ...word);
      expect(err).toBe("Error: --extra-arg needs a value");
    }
  });

  test("is refused for a value where none belongs", async () => {
    expect(await refusal("node", "join", "--once=false")).toBe("Error: --once takes no value");
    expect(await refusal("keys", "list", "--json=")).toBe("Error: --json takes no value");
  });

  test("is refused for anything but a number where one belongs", async () => {
    const deployment = ["deployments", "create", "--model", "m", "--provider", "p"];
    for (const text of ["10m", "1.9", "-5", "+5", "1e3", "0x10", "ten", "99999999999999999999"]) {
      expect(await refusal(...deployment, "--idle-timeout", text)).toBe(
        `Error: --idle-timeout needs a whole number, not '${text}'`,
      );
    }
    const adapter = ["adapters", "push", "--id", "a", "--s3-uri", "s3://b/a", "--skip-seed"];
    for (const text of ["loud", "1,5", "Infinity"]) {
      expect(await refusal(...adapter, "--default-scale", text)).toBe(
        `Error: --default-scale needs a number, not '${text}'`,
      );
    }
  });

  test("is refused for a word too many", async () => {
    for (const ids of [
      ["key-1", "key-2"],
      ["--id", "key-1", "key-2"],
      ["--key-id", "key-1", "key-2"],
    ]) {
      expect(await refusal("keys", "revoke", ...ids)).toBe(
        "Error: Unexpected word 'key-2': `ngpu keys revoke` takes one ID",
      );
    }
    expect(await refusal("providers", "add", "--id", "mac", "--name", "Mac", "Studio")).toBe(
      "Error: Unexpected word 'Studio': `ngpu providers add` takes only flags. A value that contains a space needs quotes",
    );
    // A space after a comma, and a dash that a word processor has replaced
    expect(await refusal("keys", "create", "--models", "qwen,", "gemma")).toContain("'gemma'");
    expect(await refusal("keys", "create", "—models", "qwen")).toContain("'—models'");
  });

  test("is refused for a name that no command has", async () => {
    for (const name of ["modles", "constructor"]) {
      expect(await refusal(name, "list")).toBe(
        `Error: Unknown command '${name}'. Run 'ngpu --help' for usage.`,
      );
    }
    expect(await refusal("models", "lsit")).toBe(
      "Error: Unknown command 'models lsit'. Expected one of: models list, models push, models update, models delete",
    );
    expect(await refusal("node")).toBe("Error: Unknown command 'node'. Expected one of: node join");
  });
});

describe("a command that `ngpu` understands", () => {
  test("can have a value that begins with a dash", () => {
    const login = (...password: string[]) =>
      readCommandLine(["login", "--email", "a@example.com", ...password]);
    for (const [password, ...args] of [
      ["-abc", "--password", "-abc"],
      ["--constructor", "--password", "--constructor"],
      ["--", "--password", "--"],
      ["--json", "--password=--json"],
      ["-h", "--password=-h"],
      ["a=b", "--password=a=b"],
    ] as const) {
      expect(login(...args)).toEqual({
        command: "login",
        opts: { email: "a@example.com", password },
      });
    }
  });

  test("passes every --extra-arg on, whatever it is", async () => {
    const words = ["--reasoning-effort", "low", "--json", "--help", "--ctx-size=4096", "-5", " "];
    const flags = words.flatMap((word) => ["--extra-arg", word]);
    expect(readCommandLine(["models", "update", "qwen", ...flags, "--extra-arg=--once"])).toEqual({
      command: "models update",
      opts: { id: "qwen", "extra-arg": [...words, "--once"] },
    });
    expect(await ngpu("models", "update", "qwen", ...flags)).toMatchObject({
      code: 0,
      out: "Updated model 'qwen'.",
    });
  });

  test("limits a key and a deployment as its flags say", async () => {
    const sent = async (...args: string[]) => {
      const { done } = await ngpu(...args);
      expect(done).toHaveLength(1);
      const [, method, path, body] = /^(\w+) (\S+) (.*)$/.exec(done[0]!)!;
      return [`${method} ${path}`, JSON.parse(body!)];
    };
    const key = "--name teammate --models qwen,gemma --provider mac --org team";
    expect(await sent("keys", "create", ...key.split(" "))).toEqual([
      "POST /api/v1/keys",
      {
        name: "teammate",
        allowedModels: ["qwen", "gemma"],
        providerId: "mac",
        organizationId: "team",
      },
    ]);
    const deployment =
      "--id d --model m --provider p --fallback-providers q,r --instance-type t --fallback-instance-types u,v --min-replicas 1 --max-replicas 3 --max-concurrent 5 --idle-timeout 60";
    expect(await sent("deployments", "create", ...deployment.split(" "))).toEqual([
      "POST /api/v1/deployments",
      {
        id: "d",
        modelId: "m",
        providerId: "p",
        fallbackProviderIds: ["q", "r"],
        instanceType: "t",
        fallbackInstanceTypes: ["u", "v"],
        minReplicas: 1,
        maxReplicas: 3,
        maxConcurrentPerWorker: 5,
        idleTimeoutSec: 60,
      },
    ]);
  });

  test("counts the last one of any other flag", () => {
    expect(readCommandLine(["keys", "create", "--models", "a", "--models", "b,c"])).toEqual({
      command: "keys create",
      opts: { models: ["b", "c"] },
    });
  });

  test("gets values of the right kind", () => {
    const flags = "--models qwen,,gemma, --provider mac".split(" ");
    expect(readCommandLine(["keys", "create", ...flags]).opts).toEqual({
      models: ["qwen", "gemma"],
      provider: "mac",
    });
    expect(readCommandLine(["keys", "create", "--name", " a b "]).opts).toEqual({ name: "a b" });
    expect(readCommandLine(["node", "join", "--vram-mb", "0", "--once"]).opts).toEqual({
      "vram-mb": 0,
      once: true,
    });
    for (const [text, number] of [
      ["-0.5", -0.5],
      ["1e-5", 0.00001],
    ] as const) {
      expect(readCommandLine(["adapters", "push", "--default-scale", text]).opts).toEqual({
        "default-scale": number,
      });
    }
  });

  test("can have its flags in front, its ID in a flag or behind `--`, and no second word", () => {
    for (const args of [
      ["--json", "--config", "c.json", "models", "delete", "qwen"],
      ["models", "--json", "delete", "--config=c.json", "--id", "qwen"],
      ["models", "delete", "--json", "--config", "c.json", "--", "qwen"],
    ]) {
      expect(readCommandLine(args)).toEqual({
        command: "models delete",
        opts: { id: "qwen", json: true, config: "c.json" },
      });
    }
    expect(readCommandLine(["models", "delete", "--", "--json"]).opts).toEqual({ id: "--json" });
    expect(readCommandLine(["models"]).command).toBe("models list");
    expect(readCommandLine(["adapt", "--limit", "5"])).toEqual({
      command: "adapt jobs",
      opts: { limit: 5 },
    });
  });

  test("shows the help when asked to, also with a mistake", async () => {
    for (const args of [
      [],
      ["--json"],
      ["help"],
      ["--help"],
      ["-h"],
      ["keys", "create", "--help"],
      ["keys", "create", "--modles", "qwen", "-h"],
      ["login", "--password", "--help"],
    ]) {
      const { code, done, out, err } = await ngpu(...args);
      expect([args, code, done, err]).toEqual([args, 0, [], ""]);
      expect(out).toContain("ngpu keys create [--name <label>]");
    }
  });
});

describe("the commands of `ngpu` in", () => {
  /** Splits a command as a shell does, as far as the guides need it, without what follows the command. */
  const split = (command: string) =>
    [...command.split(/ (?:\||&&|#|\.\.\.)(?: |$)/)[0]!.matchAll(/"([^"]*)"|'([^']*)'|\S+/g)].map(
      ([word, double, single]) => double ?? single ?? word,
    );
  const errorOf = (words: string[]) => {
    try {
      readCommandLine(words);
      return "";
    } catch (error) {
      return String(error);
    }
  };
  const read = (path: string) => readFileSync(join(import.meta.dir, "../../..", path), "utf8");

  test("the help are all there are, with flags that they have", async () => {
    const { out } = await ngpu("--help");
    const commands = [...out.matchAll(/^ {2}ngpu (.*)$/gm)].map(([, command]) => {
      const words = command!.replace(/ \| |\[options\]/g, " ").replace(/<(?:n|mb)>/g, "1");
      return readCommandLine(split(words.replace(/[[\]]/g, ""))).command;
    });
    expect(["help", ...commands].sort()).toEqual(Object.keys(COMMANDS).sort());
  });

  test("the guides are ones that it accepts", () => {
    const guides = new Bun.Glob("docs/**/*.md").scanSync(join(import.meta.dir, "../../.."));
    const inBlocks: string[] = [];
    const inSentences: string[] = [];
    for (const guide of ["README.md", "AGENTS.md", "packages/cli/README.md", ...guides]) {
      const text = read(guide).replace(/\\\n/g, " ");
      const block = /^ *```.*\n([^]*?)^ *```$/gm;
      for (const [, lines] of text.matchAll(block)) {
        for (const [, command] of lines!.matchAll(/^ *(?:bun run )?ngpu (.*)$/gm)) {
          inBlocks.push(command!);
        }
      }
      for (const [, command] of text.replace(block, "").matchAll(/`(?:bun run )?ngpu ([^`]+)`/g)) {
        inSentences.push(command!);
      }
    }
    expect(inBlocks.length).toBeGreaterThan(50);
    expect(inSentences.length).toBeGreaterThan(50);

    const mistakes = [
      ...inBlocks.map((command) => [command, errorOf(split(command))]),
      ...inSentences
        .map((command) => [command, errorOf(split(command))])
        // A sentence can name a flag without its value, such as `ngpu login --cluster-token`
        .filter(([, error]) => !error!.endsWith("needs a value")),
    ].filter(([, error]) => error !== "");
    expect(mistakes).toEqual([]);
  });

  test("the API reference have the flags that it names", () => {
    const entries = [
      ...read("docs/api-reference.md").matchAll(/^- \*\*`ngpu (\w+) ?([^`<]*)[^`]*`(.*)$/gm),
    ];
    expect(entries.length).toBeGreaterThan(10);
    for (const [, group, actions, text] of entries) {
      // One entry can describe several commands, such as `ngpu keys list | create | revoke`
      const commands = actions!.trim().split(" | ");
      for (const [, flag] of text!.matchAll(/`(--[\w-]+)/g)) {
        const without = commands.filter((action) =>
          errorOf(split(`${group} ${action} ${flag}`)).includes("has no flag"),
        );
        expect([group, flag, without]).not.toEqual([group, flag, commands]);
      }
    }
  });
});
