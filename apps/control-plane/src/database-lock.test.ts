import { expect, setDefaultTimeout, test } from "bun:test";
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const SERVER = join(import.meta.dir, "..");
const PASSWORD = "strong-offline-password-123!";
/** An ordinary build of SQLite. Bun brings one like it along on Linux, and uses macOS's own here. */
const ORDINARY_SQLITE = "/opt/homebrew/opt/sqlite/lib/libsqlite3.dylib";

/** A server that neither listens nor ends is stopped after this time. */
const DEADLINE_MS = 90_000;
// A new database has about a thousand files, which takes long if the disk is busy.
setDefaultTimeout(120_000);

interface Server {
  /** Missing if the server ended before it listened. */
  url?: string;
  /** What it printed to stderr, once it has ended. */
  errors: Promise<string>;
  /** Ends it as a crash does, without a chance to clean up. */
  kill(): Promise<void>;
}

interface Stage {
  /** Empty, and deleted afterwards. */
  folder: string;
  /** A place in the folder for a database that doesn't exist yet. */
  database: string;
  start(databaseUrl: string, port?: string): Promise<Server>;
}

async function onStage(run: (stage: Stage) => Promise<void>, options: { sqlite?: string } = {}) {
  const [folder, scripts] = [0, 1].map(() =>
    realpathSync(mkdtempSync(join(tmpdir(), "neargpu-database-lock-"))),
  ) as [string, string];
  const preload = join(scripts, "sqlite.ts");
  writeFileSync(
    preload,
    options.sqlite
      ? `import { Database } from "bun:sqlite"; Database.setCustomSQLite(${JSON.stringify(options.sqlite)});`
      : "",
  );
  const servers: Server[] = [];

  const start: Stage["start"] = async (databaseUrl, port = "0") => {
    const child = Bun.spawn({
      cmd: [process.execPath, "--preload", preload, "src/server.ts"],
      cwd: SERVER,
      env: {
        PATH: process.env.PATH,
        HOME: process.env.HOME,
        CONTROL_PLANE_PORT: port,
        DATABASE_URL: databaseUrl,
        SEED_LOCAL_DEFAULTS: "0",
        ALLOW_SIGN_UP: "1",
        BETTER_AUTH_SECRET: "database-lock-test-secret-min-32-chars!!",
        INTERNAL_CONTROL_SECRET: "database-lock-test-internal-secret",
      },
      stdout: "pipe",
      stderr: "pipe",
      timeout: DEADLINE_MS,
      killSignal: "SIGKILL",
    });
    const server: Server = {
      errors: new Response(child.stderr).text(),
      kill: async () => {
        child.kill("SIGKILL");
        await child.exited;
      },
    };
    servers.push(server);
    let printed = "";
    const decoder = new TextDecoder();
    for await (const chunk of child.stdout) {
      printed += decoder.decode(chunk, { stream: true });
      server.url = printed.match(/listening on (http:\/\/\S+)/)?.[1];
      if (server.url) break;
    }
    return server;
  };

  try {
    await run({ folder, database: join(folder, "db"), start });
  } finally {
    await Promise.all(servers.map((server) => server.kill()));
    chmodSync(folder, 0o755);
    rmSync(folder, { recursive: true, force: true });
    rmSync(scripts, { recursive: true, force: true });
  }
}

async function post(server: Server, path: string, body: unknown) {
  if (!server.url) throw new Error(`The server didn't start: ${await server.errors}`);
  const response = await fetch(`${server.url}${path}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  return response.status;
}

const signUp = (server: Server, email: string) =>
  post(server, "/api/auth/sign-up/email", { name: "Someone", email, password: PASSWORD });

const signIn = (server: Server, email: string) =>
  post(server, "/api/auth/sign-in/email", { email, password: PASSWORD });

async function expectInUse(server: Server, database: string) {
  expect(server.url).toBeUndefined();
  const errors = await server.errors;
  expect(errors).toContain(`The database in ${database} is in use`);
  expect(errors).toContain("DATABASE_URL");
}

/** Expects that exactly one of these got the database, and returns that one. */
async function expectOne(servers: Server[], database: string) {
  const [winner, ...others] = servers.toSorted((a, b) => Number(!a.url) - Number(!b.url));
  for (const other of others) await expectInUse(other, database);
  if (!winner?.url) throw new Error(`None started: ${await winner?.errors}`);
  return { ...winner, url: winner.url };
}

for (const [name, sqlite] of [
  ["the SQLite that Bun uses here", undefined],
  ["an ordinary SQLite", ORDINARY_SQLITE],
] as const) {
  test.concurrent.skipIf(sqlite !== undefined && !existsSync(sqlite))(
    `Only one of several starts gets a database, with ${name}`,
    () =>
      onStage(
        async ({ folder, database, start }) => {
          // Creating a database takes seconds, and so does opening one after a crash. The later
          // starts fall into that time.
          const startAll = (databaseUrls: string[]) =>
            Promise.all(
              databaseUrls.map(async (databaseUrl, index) => {
                await Bun.sleep(Math.max(0, index - 1) * 500);
                return start(databaseUrl);
              }),
            );
          const names = [database, `${database}/`, `file://${database}`];
          const first = await expectOne(await startAll(names), database);
          expect(await signUp(first, "owner@example.com")).toBe(200);
          await expectInUse(await start(database, new URL(first.url).port), database);
          expect(await signUp(first, "teammate@example.com")).toBe(200);
          await first.kill();

          const link = join(folder, "link");
          symlinkSync(database, link);
          const second = await expectOne(await startAll([link, ...names]), database);
          expect(await signIn(second, "owner@example.com")).toBe(200);
          expect(await signIn(second, "teammate@example.com")).toBe(200);
        },
        { sqlite },
      ),
  );
}

test.concurrent("One of the two files is enough, and without any of them there is a warning", () =>
  onStage(
    async ({ folder, database, start }) => {
      mkdirSync(database);
      chmodSync(folder, 0o555);
      const first = await start(database);
      expect(await signUp(first, "first@example.com")).toBe(200);
      await expectInUse(await start(database), database);
      // If that one had opened the database, the next account would be lost or the folder broken.
      expect(await signUp(first, "second@example.com")).toBe(200);
      await first.kill();
      expect(await first.errors).not.toContain("can't lock");

      // After a crash, the database opens and closes every file in its folder.
      const second = await start(database);
      await expectInUse(await start(database), database);
      expect(await signUp(second, "third@example.com")).toBe(200);
      await second.kill();

      expect(readdirSync(folder)).toEqual(["db"]);
      const inside = readdirSync(database).filter((file) => file.startsWith("control-plane"));
      expect(inside).toEqual(["control-plane.lock"]);
      rmSync(join(database, inside[0]!));
      mkdirSync(join(database, inside[0]!));
      const third = await start(database);
      for (const name of ["first", "second", "third"]) {
        expect(await signIn(third, `${name}@example.com`)).toBe(200);
      }
      await third.kill();
      expect(await third.errors).toContain(`can't lock the database in ${database}`);
    },
    { sqlite: existsSync(ORDINARY_SQLITE) ? ORDINARY_SQLITE : undefined },
  ),
);

test.concurrent("A start waits for another one that is giving up", () =>
  onStage(async ({ folder, database, start }) => {
    // Two that ask at the same moment are in each other's way for an instant. This one lets go of
    // the file as soon as the server has asked for it.
    const other = Bun.spawn({
      cmd: [
        process.execPath,
        "-e",
        `import { Database } from "bun:sqlite";
        const file = ${JSON.stringify(join(folder, "db.lock"))};
        const reader = new Database(file);
        reader.run("BEGIN");
        reader.query("SELECT * FROM sqlite_master").all();
        console.log("reading");
        const probe = new Database(file);
        try {
          for (;;) {
            probe.run("BEGIN IMMEDIATE");
            probe.run("ROLLBACK");
            await Bun.sleep(5);
          }
        } catch {
          reader.run("ROLLBACK");
          console.log("gave up");
        }`,
      ],
      stdout: "pipe",
      timeout: DEADLINE_MS,
    });
    const printed = other.stdout.pipeThrough(new TextDecoderStream()).getReader();
    expect((await printed.read()).value).toBe("reading\n");

    // With a file in the place of the folder, the server gets past the lock and no further.
    writeFileSync(database, "");
    const server = await start(database);
    expect((await printed.read()).value).toBe("gave up\n");
    expect(server.url).toBeUndefined();
    expect(await server.errors).not.toContain("is in use");
  }),
);

test.concurrent("A start leaves the database alone if its port is taken", () =>
  onStage(async ({ database, start }) => {
    // This stands for a Control Plane of version 0.4.0, which has no lock.
    const older = Bun.serve({ port: 0, hostname: "127.0.0.1", fetch: () => new Response() });
    try {
      const server = await start(database, String(older.port));
      expect(server.url).toBeUndefined();
      expect(await server.errors).toContain(`Is port ${older.port} in use?`);
      expect(existsSync(database)).toBe(false);
    } finally {
      await older.stop(true);
    }
  }),
);

test.concurrent("A database in memory has nothing to lock", () =>
  onStage(async ({ start }) => {
    const before = readdirSync(SERVER);
    const servers = await Promise.all([start("memory://"), start("memory://two")]);
    for (const server of servers) {
      expect(await signUp(server, "owner@example.com")).toBe(200);
      await server.kill();
      expect(await server.errors).not.toContain("can't lock");
    }
    expect(readdirSync(SERVER)).toEqual(before);
  }),
);
