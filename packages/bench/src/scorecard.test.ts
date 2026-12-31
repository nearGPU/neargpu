import { afterEach, describe, expect, test } from "bun:test";
import { provisionScopedBenchmarkKey } from "./scorecard.ts";

const RUN_ID = "1766680000000-1a2b3c4d";

let stop: (() => unknown) | undefined;
afterEach(() => stop?.());

/** A Control Plane that answers sign-ups with `answer` and records what they sent. */
function controlPlane(answer: () => Response) {
  const signUps: Array<{ email: string; password: string }> = [];
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(request) {
      const { pathname } = new URL(request.url);
      if (pathname === "/api/auth/sign-up/email") {
        signUps.push((await request.json()) as { email: string; password: string });
        return answer();
      }
      if (pathname === "/api/v1/keys") {
        return Response.json({ id: "key-1", rawKey: "ngpu_sk_1" }, { status: 201 });
      }
      return new Response("Not Found", { status: 404 });
    },
  });
  stop = () => server.stop(true);
  return { url: `http://127.0.0.1:${server.port}`, signUps };
}

describe("The benchmark's own API key", () => {
  test("its account has a password that the run ID doesn't give away", async () => {
    const { url, signUps } = controlPlane(() => Response.json({ token: "session" }));
    for (let run = 0; run < 2; run++) {
      expect(await provisionScopedBenchmarkKey(url, "qwen-coder", RUN_ID)).toEqual({
        apiKeyId: "key-1",
        apiKey: "ngpu_sk_1",
        token: "session",
      });
    }
    const passwords = signUps.map((signUp) => signUp.password);
    expect(new Set(passwords).size).toBe(2);
    for (const password of passwords) {
      expect(password.length).toBeGreaterThanOrEqual(32);
      for (const part of RUN_ID.split("-")) expect(password).not.toContain(part);
    }
  });

  test("a Control Plane that creates no new accounts gets a clear way out", async () => {
    const { url } = controlPlane(() =>
      Response.json({ code: "SIGN_UP_CLOSED", message: "Sign-up is closed" }, { status: 403 }),
    );
    const error = await provisionScopedBenchmarkKey(url, "qwen-coder", RUN_ID).then(
      () => "no error",
      (e: Error) => e.message,
    );
    expect(error).toContain("ngpu keys create --models qwen-coder");
    expect(error).toContain("--api-key ");
    expect(error).toContain("--api-key-id ");
  });
});
