import {
  type AppDatabase,
  account,
  deviceCode,
  invitation,
  member,
  organization as orgTable,
  session,
  user,
  verification,
} from "@neargpu/db";
import { betterAuth } from "better-auth";
import { drizzleAdapter } from "better-auth/adapters/drizzle";
import { APIError, createAuthMiddleware } from "better-auth/api";
import { bearer } from "better-auth/plugins/bearer";
import { deviceAuthorization } from "better-auth/plugins/device-authorization";
import { organization } from "better-auth/plugins/organization";

export interface AuthConfigOptions {
  baseURL?: string;
  secret?: string;
  /**
   * Lets anyone create an account. Otherwise only the first account can be
   * created. Defaults to true when `ALLOW_SIGN_UP` is `1`.
   */
  allowSignUp?: boolean;
}

export function createAuth(db: AppDatabase, options: AuthConfigOptions = {}) {
  const envSecret = typeof process !== "undefined" ? process.env.BETTER_AUTH_SECRET : undefined;
  const envBaseUrl = typeof process !== "undefined" ? process.env.BETTER_AUTH_URL : undefined;
  const envAllowSignUp = typeof process !== "undefined" ? process.env.ALLOW_SIGN_UP : undefined;
  const secret = options.secret ?? envSecret ?? "dev-only-neargpu-control-secret-min-32-chars!!";
  const baseURL = options.baseURL ?? envBaseUrl ?? "http://127.0.0.1:3001";
  const allowSignUp = options.allowSignUp ?? envAllowSignUp === "1";

  // Every account is an operator: it can change the whole catalog and use every
  // model. So the first account closes sign-up behind it.
  async function requireOpenSignUp() {
    if (allowSignUp) return;
    const [existing] = await db.select({ id: user.id }).from(user).limit(1);
    if (!existing) return;
    throw new APIError("FORBIDDEN", {
      code: "SIGN_UP_CLOSED",
      message:
        "Sign-up is closed: this control plane already has an account. Sign in instead, or set ALLOW_SIGN_UP=1 on the control plane while a teammate signs up.",
    });
  }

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
    hooks: {
      // Before the endpoint looks the email up, so that a refusal doesn't tell
      // whether that email has an account.
      before: createAuthMiddleware(async (ctx) => {
        if (ctx.path === "/sign-up/email") await requireOpenSignUp();
      }),
    },
    databaseHooks: {
      // Holds for every way of creating a user, whichever endpoint it starts from.
      user: { create: { before: requireOpenSignUp } },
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
