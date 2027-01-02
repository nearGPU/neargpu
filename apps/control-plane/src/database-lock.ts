import { Database, SQLiteError } from "bun:sqlite";
import { existsSync, realpathSync } from "node:fs";
import { join, resolve } from "node:path";
import { createDatabase } from "@neargpu/db";

/** A lock ends with its connection, so these have to stay until the process ends. */
const locks = new Map<string, Database>();

export class DatabaseInUseError extends Error {
  override name = "DatabaseInUseError";

  constructor(folder: string) {
    super(
      `The database in ${folder} is in use by another Control Plane. Stop that one first, or set DATABASE_URL to another folder.`,
    );
  }
}

/**
 * Opens the database, and keeps other Control Planes away from its folder until this process ends.
 * The built-in database runs inside the process and doesn't notice a second one, and two at once
 * destroy the data.
 *
 * It locks two files, because each one covers what the other can't. The file beside the folder is
 * there before a new database is. The file in the folder is shared by containers that have only the
 * folder in common, and works where nobody can write beside it.
 */
export async function openDatabase(
  databaseUrl: string,
  address: { hostname: string; port: number },
) {
  const folder = databaseFolder(databaseUrl);
  if (!folder) return createDatabase({ databaseUrl });

  const beside = lock(`${folder}.lock`, folder);
  const inside = join(folder, "control-plane.lock");
  // A new database needs an empty folder, so there the file has to wait.
  if (existsSync(join(folder, "PG_VERSION"))) lock(inside, folder);

  // A Control Plane of version 0.4.0 or older has no lock. But if one is still running during an
  // update, it has the port, and then this fails before the database is touched.
  await Bun.serve({ ...address, fetch: () => new Response(null, { status: 503 }) }).stop(true);

  const database = createDatabase({ databaseUrl: folder });
  await database.pglite?.waitReady;
  // Unless it was closed properly, the database has just opened and closed every file in its
  // folder. On Linux, a process loses its lock on a file with that, so this one is taken again.
  if (!lock(inside, folder) && !beside) {
    console.warn(
      `[control-plane] can't lock the database in ${folder}. Don't start a second Control Plane on it, because two at once destroy the data.`,
    );
  }
  return database;
}

/** Locks a file until the process ends. Returns false if it isn't possible with this file. */
function lock(file: string, folder: string) {
  try {
    let db = locks.get(file);
    if (!db) {
      db = new Database(file);
      locks.set(file, db);
      // Of two that ask at the same moment, SQLite can refuse both unless they may ask again.
      db.run("PRAGMA busy_timeout = 1000");
      // Otherwise a crash leaves a journal file behind.
      db.run("PRAGMA journal_mode = MEMORY");
    }
    if (db.inTransaction) db.run("ROLLBACK");
    db.run("BEGIN EXCLUSIVE");
    return true;
  } catch (error) {
    const inUse = error instanceof SQLiteError && error.code?.startsWith("SQLITE_BUSY");
    if (inUse) throw new DatabaseInUseError(folder);
    return false;
  }
}

/** The folder of a built-in database by its real name, so that a link leads to the same files. */
function databaseFolder(databaseUrl: string) {
  const path = databaseUrl.replace(/^file:\/\//, "");
  if (!path || /^(postgres|postgresql|memory|idb|opfs-ahp):\/\//.test(path)) return undefined;
  return existsSync(path) ? realpathSync(path) : resolve(path);
}
