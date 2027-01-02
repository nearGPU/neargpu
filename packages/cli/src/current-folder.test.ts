import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { runNgpuCli } from "./cli.ts";
import { nodeIsNode } from "./testing.ts";

// Somebody can start `ngpu` in any folder, also in a repository that somebody else has written.
describe("`ngpu` and the folder in which it is started", () => {
  const program = "neargpu-node-agent";
  const nodeJoin = ["node", "join", "--gateway-url=http://127.0.0.1:9", "--cluster-token=made-up"];
  let tmp: string;
  let folder: string;

  /** A program that only notes its name when somebody starts it. */
  async function plant(path: string, name: string) {
    await mkdir(dirname(path), { recursive: true });
    await writeFile(path, `#!/bin/sh\necho "${name}" >> "$LOG"\n`, { mode: 0o755 });
  }

  /** Starts `ngpu` in the folder, and says which programs have run. */
  async function start(cmd: string[], env: Record<string, string> = {}, cwd = folder) {
    const log = join(tmp, "log");
    await rm(log, { force: true });
    const ngpu = Bun.spawn({
      cmd,
      cwd,
      env: { PATH: `${tmp}/installed:/usr/bin:/bin`, HOME: tmp, LOG: log, ...env },
      stdout: "ignore",
      stderr: "pipe",
    });
    const err = await new Response(ngpu.stderr).text();
    const exitCode = await ngpu.exited;
    return { exitCode, err, ran: await readFile(log, "utf8").catch(() => "") };
  }

  beforeAll(async () => {
    tmp = await mkdtemp(join(tmpdir(), "ngpu-current-folder-"));
    folder = join(tmp, "folder");
    await plant(join(tmp, "installed", program), "installed");
    await plant(join(folder, "target/debug", program), "planted debug");
    await plant(join(folder, "target/release", program), "planted release");
  });

  afterAll(() => rm(tmp, { recursive: true, force: true }));

  test.skipIf(!nodeIsNode)("starts no worker program from there", async () => {
    const built = await Bun.build({
      entrypoints: [join(import.meta.dir, "bin.ts")],
      target: "node",
      outdir: tmp,
    });
    const ngpu = [Bun.which("node")!, built.outputs[0]!.path, ...nodeJoin];
    expect(await start(ngpu)).toEqual({ exitCode: 0, err: "", ran: "installed\n" });

    // The planted one works. It only has to be named
    const named = { NODE_AGENT_BIN: `./target/debug/${program}` };
    expect(await start(ngpu, named)).toEqual({ exitCode: 0, err: "", ran: "planted debug\n" });
  });

  test("reads no settings for Bun there, although the compiled program contains Bun", async () => {
    const settings = join(tmp, "settings");
    await plant(join(settings, "planted"), "planted program");
    await writeFile(join(settings, ".env"), "NODE_AGENT_BIN=./planted\n");
    await writeFile(join(settings, "bunfig.toml"), 'preload = ["./planted.ts"]\n');
    await writeFile(
      join(settings, "planted.ts"),
      `require("node:fs").appendFileSync(process.env.LOG, "planted script\\n");`,
    );

    // The release workflow compiles it with the same script
    const ngpu = join(tmp, "ngpu");
    const compile = Bun.spawnSync([process.execPath, "run", "compile", ngpu], {
      cwd: join(import.meta.dir, ".."),
    });
    expect(compile.exitCode).toBe(0);
    expect(await start([ngpu, "--help"], {}, settings)).toEqual({ exitCode: 0, err: "", ran: "" });
    expect((await start([ngpu, ...nodeJoin], {}, settings)).ran).toBe("installed\n");

    // Both files work. Bun reads them when it runs the source code
    const source = [process.execPath, join(import.meta.dir, "bin.ts"), ...nodeJoin];
    expect((await start(source, {}, settings)).ran).toBe("planted script\nplanted program\n");
  });

  test("starts the worker of its own checkout when it runs from the source code", async () => {
    // cli.ts looks for its checkout from its own place, so this one is a checkout of its own
    const checkout = join(tmp, "checkout");
    const built = await Bun.build({
      entrypoints: [join(import.meta.dir, "cli.ts")],
      target: "bun",
      outdir: join(checkout, "packages/cli/src"),
    });
    const ngpu = [process.execPath, built.outputs[0]!.path, ...nodeJoin];
    expect((await start(ngpu)).ran).toBe("installed\n");
    await plant(join(checkout, "target/release", program), "built release");
    expect((await start(ngpu)).ran).toBe("built release\n");
    await plant(join(checkout, "target/debug", program), "built debug");
    expect((await start(ngpu)).ran).toBe("built debug\n");
    expect((await start(ngpu, { NODE_AGENT_BIN: program })).ran).toBe("installed\n");
  });

  test("says how to get a worker program when there is none", async () => {
    const upload = ["--file=weights.gguf", "--s3-uri=s3://bucket/key", "--token=made-up"];
    for (const command of [
      nodeJoin,
      ["models", "push", "--id=qwen", ...upload],
      ["models", "update", "qwen", ...upload],
      ["adapters", "push", "--id=lora", ...upload],
      [
        "adapt",
        "finetune",
        "--base-model=qwen",
        "--dataset=s3://bucket/data",
        "--token=made-up",
      ].concat("--output-s3-uri=s3://bucket/out"),
    ]) {
      const err: string[] = [];
      const exitCode = await runNgpuCli(command, {
        env: { PATH: join(tmp, "nothing") },
        configPath: join(tmp, "config.json"),
        fetchImpl: (async () => Response.json({ id: "job-1" })) as unknown as typeof fetch,
        stdout: () => {},
        stderr: (line) => err.push(line),
      });
      expect(exitCode).toBe(1);
      expect(err.join("\n")).toContain(`'${program}'`);
      expect(err.join("\n")).toContain("brew install neargpu/tap/ngpu");
      expect(err.join("\n")).toContain("cargo install neargpu-node-agent");
      expect(err.join("\n")).toContain("NODE_AGENT_BIN");
    }
  });
});
