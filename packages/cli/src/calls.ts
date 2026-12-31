import { type CatalogAccess, requireToken, serverOf } from "./config.ts";

/**
 * Sends a request, and fails if the answer is a redirect. By itself, `fetch` would repeat the request at any
 * server, with the cluster token and sometimes with the body, which can hold a password or a provider's key.
 */
export async function send(
  fetchImpl: typeof fetch,
  url: string,
  init: RequestInit = {},
): Promise<Response> {
  const res = await fetchImpl(url, { ...init, redirect: "manual" });
  const location = res.headers.get("location");
  if (res.status >= 300 && res.status < 400 && location !== null && URL.canParse(location, url)) {
    const next = new URL(location, url).href;
    throw new Error(
      `The answer from ${serverOf(url)} is a redirect to ${serverOf(next) ?? "no HTTP server"}, which is not followed`,
    );
  }
  return res;
}

/** Reads an answer as JSON. Text that is none ends up in `raw`. */
export async function readJsonSafe(res: Response): Promise<Record<string, unknown>> {
  const text = await res.text();
  if (!text) return {};
  try {
    const parsed = JSON.parse(text) as unknown;
    return parsed && typeof parsed === "object"
      ? (parsed as Record<string, unknown>)
      : { raw: text };
  } catch {
    return { raw: text };
  }
}

/** Calls a route of the catalog with the operator's login, and returns the answer to a call that worked. */
export async function callCatalog(
  fetchImpl: typeof fetch,
  cfg: CatalogAccess,
  method: string,
  path: string,
  payload?: object,
): Promise<Record<string, unknown>> {
  const res = await send(fetchImpl, `${cfg.controlPlaneUrl}${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${requireToken(cfg)}`,
      ...(payload ? { "Content-Type": "application/json" } : {}),
    },
    ...(payload ? { body: JSON.stringify(payload) } : {}),
  });
  const body = await readJsonSafe(res);
  if (res.ok) return body;
  const reason =
    res.status === 401
      ? `the login has ended, or isn't valid at ${cfg.controlPlaneUrl}. Run \`ngpu login\` again, or pass another login with \`--token <bearer>\`.`
      : JSON.stringify(body);
  throw new Error(`${method} ${path.replace(/\?.*/, "")} failed (${res.status}): ${reason}`);
}
