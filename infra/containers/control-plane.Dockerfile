# nearGPU Bun Control Plane container (AWS ECS Fargate / App Runner / self-hosted)
FROM oven/bun:1-slim AS deps
WORKDIR /app

COPY package.json bun.lock tsconfig.json ./
COPY patches ./patches
COPY packages/db/package.json ./packages/db/package.json
COPY apps/control-plane/package.json ./apps/control-plane/package.json

RUN bun install --frozen-lockfile

FROM oven/bun:1-slim AS runtime
WORKDIR /app

COPY --from=deps /app/node_modules ./node_modules
COPY --from=deps /app/packages/db/node_modules ./packages/db/node_modules
COPY --from=deps /app/apps/control-plane/node_modules ./apps/control-plane/node_modules
COPY package.json tsconfig.json ./
COPY packages/db ./packages/db
COPY apps/control-plane ./apps/control-plane

ENV NODE_ENV=production
ENV CONTROL_PLANE_HOST=0.0.0.0
ENV CONTROL_PLANE_PORT=3001
ENV SEED_LOCAL_DEFAULTS=0
EXPOSE 3001

USER bun
CMD ["bun", "apps/control-plane/src/server.ts"]
