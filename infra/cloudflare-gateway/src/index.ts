/**
 * Cloudflare Containers Durable-Object Gateway Wrapper (`scheduling_policy = "durable_object"`).
 *
 * Pins all incoming `/v1/*` HTTP/SSE inference traffic and `/internal/tunnel` `Upgrade: websocket`
 * standby/remote worker connections to a single named `gateway.Dockerfile` container instance
 * (`primary-gateway`) so connected WebSocket worker tunnels and incoming inference requests
 * always land on the same in-memory `ScaleToZeroCoordinator`.
 */

export const SINGLETON_GATEWAY_INSTANCE_NAME = "primary-gateway";
export const GATEWAY_CONTAINER_PORT = 8080;

export interface ContainerTcpPort {
  fetch(input: string | URL | Request, init?: RequestInit): Promise<Response>;
}

export interface CloudflareContainerControl {
  readonly running: boolean;
  start(options?: { env?: Record<string, string>; enableInternet?: boolean }): void;
  getTcpPort(port: number): ContainerTcpPort;
}

export interface DurableObjectContainerContext {
  readonly container?: CloudflareContainerControl;
}

export interface DurableObjectIdLike {
  toString(): string;
}

export interface DurableObjectStubLike {
  fetch(request: Request): Promise<Response>;
}

export interface DurableObjectNamespaceLike {
  idFromName(name: string): DurableObjectIdLike;
  get(id: DurableObjectIdLike): DurableObjectStubLike;
}

export interface GatewayWorkerEnv {
  INFERENCE_GATEWAY: DurableObjectNamespaceLike;
  CONTROL_PLANE_URL: string;
  INTERNAL_CONTROL_SECRET: string;
  GATEWAY_CLUSTER_TOKEN?: string;
  GATEWAY_PUBLIC_CONTROL_URL?: string;
  WORKER_CONTAINER_IMAGE?: string;
  RUNPOD_MIN_CUDA_VERSION?: string;
  WORKER_JOIN_TIMEOUT_SEC?: string;
  COLD_START_TIMEOUT_SEC?: string;
  S3_ENDPOINT_URL?: string;
}

export function buildGatewayContainerEnv(
  env: GatewayWorkerEnv,
  requestOrigin: string,
): Record<string, string> {
  const vars: Record<string, string> = {
    GATEWAY_PUBLIC_ADDR: `0.0.0.0:${GATEWAY_CONTAINER_PORT}`,
    GATEWAY_INTERNAL_ADDR: "0.0.0.0:8081",
    CONTROL_PLANE_URL: env.CONTROL_PLANE_URL,
    INTERNAL_CONTROL_SECRET: env.INTERNAL_CONTROL_SECRET,
    GATEWAY_PUBLIC_CONTROL_URL:
      env.GATEWAY_PUBLIC_CONTROL_URL && env.GATEWAY_PUBLIC_CONTROL_URL.trim().length > 0
        ? env.GATEWAY_PUBLIC_CONTROL_URL.trim()
        : requestOrigin,
  };

  if (env.GATEWAY_CLUSTER_TOKEN) {
    vars.GATEWAY_CLUSTER_TOKEN = env.GATEWAY_CLUSTER_TOKEN;
  }
  if (env.WORKER_CONTAINER_IMAGE) {
    vars.WORKER_CONTAINER_IMAGE = env.WORKER_CONTAINER_IMAGE;
  }
  // Blank is a value of its own here: the image doesn't use CUDA
  if (env.RUNPOD_MIN_CUDA_VERSION !== undefined) {
    vars.RUNPOD_MIN_CUDA_VERSION = env.RUNPOD_MIN_CUDA_VERSION;
  }
  if (env.WORKER_JOIN_TIMEOUT_SEC) {
    vars.WORKER_JOIN_TIMEOUT_SEC = env.WORKER_JOIN_TIMEOUT_SEC;
  }
  if (env.COLD_START_TIMEOUT_SEC) {
    vars.COLD_START_TIMEOUT_SEC = env.COLD_START_TIMEOUT_SEC;
  }
  if (env.S3_ENDPOINT_URL) {
    vars.S3_ENDPOINT_URL = env.S3_ENDPOINT_URL;
  }

  return vars;
}

export class InferenceGatewayContainer {
  protected readonly ctx: DurableObjectContainerContext;
  protected readonly env: GatewayWorkerEnv;
  private bootPromise: Promise<void> | null = null;

  constructor(ctx: DurableObjectContainerContext, env: GatewayWorkerEnv) {
    this.ctx = ctx;
    this.env = env;
  }

  private async ensureContainerReady(
    container: CloudflareContainerControl,
    requestOrigin: string,
  ): Promise<void> {
    if (!container.running) {
      container.start({
        enableInternet: true,
        env: buildGatewayContainerEnv(this.env, requestOrigin),
      });
      this.bootPromise = null;
    }

    if (!this.bootPromise) {
      this.bootPromise = (async () => {
        const port = container.getTcpPort(GATEWAY_CONTAINER_PORT);
        for (let attempt = 0; attempt < 40; attempt += 1) {
          try {
            const res = await port.fetch("http://container/health");
            if (res.ok) {
              return;
            }
          } catch {
            // Container process is still binding :8080; retry shortly.
          }
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
        throw new Error(
          "Timed out waiting for Rust neargpu-gateway container to pass /health on :8080",
        );
      })();
    }

    try {
      await this.bootPromise;
    } catch (err) {
      this.bootPromise = null;
      throw err;
    }
  }

  async fetch(request: Request): Promise<Response> {
    const container = this.ctx.container;
    if (!container) {
      return Response.json(
        {
          error:
            "Cloudflare Containers runtime binding (`ctx.container`) is not attached to InferenceGatewayContainer.",
        },
        { status: 503 },
      );
    }

    // The Gateway would stop at its start, and its reason would only be in the container's log.
    if (!this.env.GATEWAY_CLUSTER_TOKEN?.trim()) {
      return Response.json(
        {
          error:
            "GATEWAY_CLUSTER_TOKEN is missing, and the Gateway doesn't start without it. Set it to a random value with `wrangler secret put GATEWAY_CLUSTER_TOKEN`.",
        },
        { status: 500 },
      );
    }

    const origin = new URL(request.url).origin;
    await this.ensureContainerReady(container, origin);

    // Forward the original Request verbatim so `Upgrade: websocket`, `Authorization`,
    // `x-cluster-token`, and streaming request/response bodies remain completely intact.
    const tcpPort = container.getTcpPort(GATEWAY_CONTAINER_PORT);
    return await tcpPort.fetch(request);
  }
}

export default {
  async fetch(request: Request, env: GatewayWorkerEnv): Promise<Response> {
    const id = env.INFERENCE_GATEWAY.idFromName(SINGLETON_GATEWAY_INSTANCE_NAME);
    const stub = env.INFERENCE_GATEWAY.get(id);
    return await stub.fetch(request);
  },
};
