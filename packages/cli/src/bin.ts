#!/usr/bin/env node
// Entry point of the published `ngpu` bundle (`bun run build` in this
// package). In the repository, `bun run ngpu` runs cli.ts directly instead.
import { runNgpuCli } from "./cli.ts";

process.exit(await runNgpuCli(process.argv.slice(2)));
