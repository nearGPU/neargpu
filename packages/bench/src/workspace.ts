import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, normalize, relative, resolve } from "node:path";
import type { BenchTask } from "./types.ts";

export interface MaterializedWorkspace {
  workdir: string;
  baseCommit: string;
  cleanup: () => Promise<void>;
}

/** The environment for the programs of a task. A model has written the code that some of them run. */
function envWithoutLogins(): Record<string, string | undefined> {
  return { ...process.env, NGPU_TOKEN: undefined, NGPU_CLUSTER_TOKEN: undefined };
}

export async function execCommand(
  cmd: string[],
  opts: {
    cwd: string;
    env?: Record<string, string | undefined>;
    stdinText?: string;
    timeoutMs?: number;
  },
): Promise<{
  exitCode: number;
  stdout: string;
  stderr: string;
  timedOut: boolean;
}> {
  const proc = Bun.spawn({
    cmd,
    cwd: opts.cwd,
    env: opts.env ?? envWithoutLogins(),
    stdin: opts.stdinText !== undefined ? new Blob([opts.stdinText]) : "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });

  let timedOut = false;
  const timer =
    opts.timeoutMs !== undefined
      ? setTimeout(() => {
          timedOut = true;
          try {
            proc.kill("SIGTERM");
          } catch {
            // ignore
          }
          setTimeout(() => {
            try {
              proc.kill("SIGKILL");
            } catch {
              // ignore
            }
          }, 500);
        }, opts.timeoutMs)
      : undefined;

  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  if (timer !== undefined) {
    clearTimeout(timer);
  }
  return { exitCode, stdout, stderr, timedOut };
}

export function resolveSafeWorkspacePath(workdir: string, relPath: string): string {
  const root = resolve(workdir);
  const cleaned = normalize(relPath).replace(/^[/\\]+/, "");
  const full = resolve(root, cleaned);
  const rel = relative(root, full);
  if (rel.startsWith("..") || rel.includes(`..${"/"}`) || rel.includes(`..${"\\"}`)) {
    throw new Error(`Path escapes workspace root: ${relPath}`);
  }
  return full;
}

export async function writeWorkspaceFiles(
  workdir: string,
  files: Record<string, string>,
): Promise<void> {
  for (const [relPath, content] of Object.entries(files)) {
    const target = resolveSafeWorkspacePath(workdir, relPath);
    await mkdir(dirname(target), { recursive: true });
    await writeFile(target, content, "utf8");
  }
}

export async function materializeGitWorkspace(
  task: BenchTask,
  parentTmpDir = tmpdir(),
): Promise<MaterializedWorkspace> {
  const workdir = await mkdtemp(join(parentTmpDir, `neargpu-bench-${task.instanceId}-`));
  const cleanup = async () => {
    await rm(workdir, { recursive: true, force: true });
  };

  try {
    if (task.repoSourcePath) {
      const cloneRes = await execCommand(
        ["git", "clone", "--quiet", task.repoSourcePath, workdir],
        { cwd: parentTmpDir, timeoutMs: 60_000 },
      );
      if (cloneRes.exitCode !== 0) {
        throw new Error(`git clone failed: ${cloneRes.stderr}`);
      }
      if (task.baseCommit) {
        const coRes = await execCommand(["git", "checkout", "--quiet", task.baseCommit], {
          cwd: workdir,
          timeoutMs: 30_000,
        });
        if (coRes.exitCode !== 0) {
          throw new Error(`git checkout ${task.baseCommit} failed: ${coRes.stderr}`);
        }
      }
    } else if (task.workspaceFiles) {
      await writeWorkspaceFiles(workdir, task.workspaceFiles);
      const initRes = await execCommand(["git", "init", "-q", "-b", "main"], {
        cwd: workdir,
      });
      if (initRes.exitCode !== 0) {
        throw new Error(`git init failed: ${initRes.stderr}`);
      }
      await execCommand(["git", "add", "-A"], { cwd: workdir });
      const commitRes = await execCommand(
        [
          "git",
          "-c",
          "user.name=Bench Runner",
          "-c",
          "user.email=bench@local.inference",
          "-c",
          "commit.gpgsign=false",
          "commit",
          "-q",
          "-m",
          "base",
        ],
        { cwd: workdir },
      );
      if (commitRes.exitCode !== 0) {
        throw new Error(`git commit failed: ${commitRes.stderr}`);
      }
    } else {
      throw new Error(`Task '${task.instanceId}' must provide workspaceFiles or repoSourcePath`);
    }

    const revRes = await execCommand(["git", "rev-parse", "HEAD"], {
      cwd: workdir,
    });
    if (revRes.exitCode !== 0) {
      throw new Error(`git rev-parse HEAD failed: ${revRes.stderr}`);
    }

    return {
      workdir,
      baseCommit: revRes.stdout.trim(),
      cleanup,
    };
  } catch (err) {
    await cleanup();
    throw err;
  }
}

export async function captureUnifiedGitDiff(workdir: string, baseCommit: string): Promise<string> {
  // Intent-to-add untracked files so newly created files appear in `git diff`
  await execCommand(["git", "add", "-N", "."], { cwd: workdir });
  const diffRes = await execCommand(["git", "diff", "--binary", baseCommit], {
    cwd: workdir,
  });
  if (diffRes.exitCode !== 0) {
    throw new Error(`git diff failed: ${diffRes.stderr}`);
  }
  return diffRes.stdout;
}
