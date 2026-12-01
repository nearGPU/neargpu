import { type VercelConfig } from "@vercel/config/v1";

export const config: VercelConfig = {
  framework: "hono",
  buildCommand: "bun run --cwd ../.. typecheck",
};
