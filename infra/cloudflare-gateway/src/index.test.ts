import { describe, expect, test } from "bun:test";
import gatewayWorker, {
  buildGatewayContainerEnv,
  type CloudflareContainerControl,
  GATEWAY_CONTAINER_PORT,
  type GatewayWorkerEnv,
  InferenceGatewayContainer,
  SINGLETON_GATEWAY_INSTANCE_NAME,
} from "./index.ts";

describe("Cloudflare Containers Durable-Object Gateway Wrapper", () => {
  test("pins both Upgrade: websocket /internal/tunnel and HTTP/SSE /v1/* requests to singleton container while preserving auth headers", async () => {
    const requestedInstanceNames: string[] = [];
    const forwardedRequests: Request[] = [];
    let containerRunning = false;
    let startedEnv: Record<string, string> | undefined;

    const fakeContainer: CloudflareContainerControl = {
      get running() {
        return containerRunning;
      },
      start(options) {
        containerRunning = true;
        startedEnv = options?.env;
      },
      getTcpPort(port) {
        expect(port).toBe(GATEWAY_CONTAINER_PORT);
        return {
          async fetch(input, init) {
            const req = input instanceof Request ? input : new Request(String(input), init);
            const url = new URL(req.url);
            if (url.pathname === "/health") {
              return Response.json({ status: "ok" });
            }
            forwardedRequests.push(req);
            if (url.pathname === "/internal/tunnel") {
              return new Response(null, {
                status: 200,
                headers: {
                  "x-forwarded-upgrade": req.headers.get("upgrade") ?? "",
                },
              });
            }
            return new Response(
              'data: {"choices":[{"delta":{"content":"OK"}}]}\n\ndata: [DONE]\n\n',
              {
                status: 200,
                headers: { "content-type": "text/event-stream" },
              },
            );
          },
        };
      },
    };

    let singletonDoInstance: InferenceGatewayContainer | null = null;
    const env: GatewayWorkerEnv = {
      CONTROL_PLANE_URL: "https://cp.example.com",
      INTERNAL_CONTROL_SECRET: "internal-shared-secret",
      GATEWAY_CLUSTER_TOKEN: "cluster-token-secret-123",
      WORKER_CONTAINER_IMAGE: "ghcr.io/example/neargpu-worker-cuda:latest",
      INFERENCE_GATEWAY: {
        idFromName(name) {
          requestedInstanceNames.push(name);
          return { toString: () => `do-id:${name}` };
        },
        get(_id) {
          if (!singletonDoInstance) {
            singletonDoInstance = new InferenceGatewayContainer({ container: fakeContainer }, env);
          }
          return singletonDoInstance;
        },
      },
    };

    // 1. Standby Mac connects outbound via `Upgrade: websocket` on `/internal/tunnel`
    const wsUpgradeReq = new Request("https://gw.example.com/internal/tunnel", {
      method: "GET",
      headers: {
        Upgrade: "websocket",
        Connection: "Upgrade",
        "x-cluster-token": "cluster-token-secret-123",
      },
    });
    const wsRes = await gatewayWorker.fetch(wsUpgradeReq, env);
    expect(wsRes.status).toBe(200);
    expect(wsRes.headers.get("x-forwarded-upgrade")).toBe("websocket");

    // 2. Coding harness sends streaming `/v1/chat/completions` to the exact same singleton container
    const chatReq = new Request("https://gw.example.com/v1/chat/completions", {
      method: "POST",
      headers: {
        "Content-Type": "application/json",
        Authorization: "Bearer ngpu_sk_live_test_999",
      },
      body: JSON.stringify({
        model: "qwen-coder",
        stream: true,
        messages: [{ role: "user", content: "Hello!" }],
      }),
    });
    const chatRes = await gatewayWorker.fetch(chatReq, env);
    expect(chatRes.status).toBe(200);
    expect(await chatRes.text()).toContain("data: [DONE]");

    // Verify deterministic singleton Durable Object routing & container startup env
    expect(requestedInstanceNames).toEqual([
      SINGLETON_GATEWAY_INSTANCE_NAME,
      SINGLETON_GATEWAY_INSTANCE_NAME,
    ]);
    expect(startedEnv?.CONTROL_PLANE_URL).toBe("https://cp.example.com");
    expect(startedEnv?.GATEWAY_PUBLIC_CONTROL_URL).toBe("https://gw.example.com");
    expect(startedEnv?.GATEWAY_CLUSTER_TOKEN).toBe("cluster-token-secret-123");

    // Verify critical headers survived verbatim on both requests
    expect(forwardedRequests.length).toBe(2);
    expect(forwardedRequests[0]!.headers.get("upgrade")).toBe("websocket");
    expect(forwardedRequests[0]!.headers.get("x-cluster-token")).toBe("cluster-token-secret-123");
    expect(forwardedRequests[1]!.headers.get("authorization")).toBe("Bearer ngpu_sk_live_test_999");
  });

  test("passes on which CUDA version the worker image needs, also when it needs none", () => {
    for (const version of ["13.0", "", undefined]) {
      const env = {
        CONTROL_PLANE_URL: "https://cp.example.com",
        INTERNAL_CONTROL_SECRET: "internal-shared-secret",
        RUNPOD_MIN_CUDA_VERSION: version,
      } as GatewayWorkerEnv;

      const vars = buildGatewayContainerEnv(env, "https://gw.example.com");

      expect(vars.RUNPOD_MIN_CUDA_VERSION).toBe(version as string);
      expect("RUNPOD_MIN_CUDA_VERSION" in vars).toBe(version !== undefined);
    }
  });

  test("passes on how long a machine may take to start, and leaves the defaults to the Gateway", () => {
    const secrets = {
      CONTROL_PLANE_URL: "https://cp.example.com",
      INTERNAL_CONTROL_SECRET: "internal-shared-secret",
    } as GatewayWorkerEnv;
    const limits = { WORKER_JOIN_TIMEOUT_SEC: "900", COLD_START_TIMEOUT_SEC: "1200" };

    const vars = buildGatewayContainerEnv({ ...secrets, ...limits }, "https://gw.example.com");
    expect(vars).toMatchObject(limits);

    const defaults = buildGatewayContainerEnv(secrets, "https://gw.example.com");
    for (const name of Object.keys(limits)) {
      expect(name in defaults).toBe(false);
    }
  });

  test("names a missing cluster token instead of starting a container that would stop at once", async () => {
    for (const token of [undefined, "", "  "]) {
      let started = 0;
      const fakeContainer: CloudflareContainerControl = {
        running: false,
        start() {
          started += 1;
        },
        getTcpPort: () => ({ fetch: async () => Response.json({ status: "ok" }) }),
      };
      const env = {
        CONTROL_PLANE_URL: "https://cp.example.com",
        INTERNAL_CONTROL_SECRET: "internal-shared-secret",
        GATEWAY_CLUSTER_TOKEN: token,
      } as GatewayWorkerEnv;
      const container = new InferenceGatewayContainer({ container: fakeContainer }, env);

      const res = await container.fetch(new Request("https://gw.example.com/v1/models"));

      expect(res.status).toBe(500);
      expect(await res.text()).toContain("GATEWAY_CLUSTER_TOKEN");
      expect(started).toBe(0);
    }
  });
});
