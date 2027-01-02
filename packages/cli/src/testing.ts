/** Without Node, `bun run` puts Bun into the PATH under the name `node`. */
export const nodeIsNode =
  Bun.which("node") !== null &&
  Bun.spawnSync(["node", "-p", "typeof Bun"]).stdout.toString().trim() === "undefined";
