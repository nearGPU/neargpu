import { type AppDatabase, account, deviceCode, invitation, member, organization as orgTable, session, user, verification } from "@neargpu/db";
import { betterAuth } from "better-auth";
import { drizzleAdapter } from "better-auth/adapters/drizzle";
import { bearer } from "better-auth/plugins/bearer";
import { deviceAuthorization } from "better-auth/plugins/device-authorization";
import { organization } from "better-auth/plugins/organization";

export interface AuthConfigOptions {
  baseURL?: string;
  secret?: string;
}

export function createAuth(db: AppDatabase, options: AuthConfigOptions = {}) {
  const secret =
    options.secret ??
    process.env.BETTER_AUTH_SECRET ??
    "dev-only-neargpu-control-secret-min-32-chars!!";
  const baseURL =
    options.baseURL ??
    process.env.BETTER_AUTH_URL ??
    "http://127.0.0.1:3001";

  return betterAuth({
    appName: "nearGPU Control Plane",
    baseURL,
    secret,
    database: drizzleAdapter(db, {
      provider: "pg",
      schema: {
        user,
        session,
        account,
        verification,
        organization: orgTable,
        member,
        invitation,
        deviceCode,
      },
    }),
    emailAndPassword: {
      enabled: true,
    },
    plugins: [
      bearer(),
      organization(),
      deviceAuthorization({
        verificationUri: "/device",
      }),
    ],
  });
}

export type ControlPlaneAuth = ReturnType<typeof createAuth>;
