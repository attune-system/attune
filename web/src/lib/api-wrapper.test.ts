import { Buffer } from "node:buffer";
import { createHash, webcrypto } from "node:crypto";
import axios, { AxiosError } from "axios";
import { afterEach, beforeAll, expect, it, vi } from "vitest";
import { apiClient } from "./api-client";
import {
  configureAxiosDefaults,
  isTokenExpired,
  isTokenExpiringSoon,
} from "./api-wrapper";
import { refreshSessionForApi } from "./session-refresh";

vi.mock("./session-refresh", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./session-refresh")>()),
  refreshSessionForApi: vi.fn(),
}));

beforeAll(() => configureAxiosDefaults());
afterEach(() => vi.unstubAllGlobals());

it.each([
  ["a>", "-"],
  ["a?", "_"],
])(
  "reads expiration from a base64url token for %s",
  (login, base64urlCharacter) => {
    const exp = Math.floor(Date.now() / 1000) + 600;
    const payload = Buffer.from(JSON.stringify({ login, exp })).toString(
      "base64url",
    );
    expect(payload).toContain(base64urlCharacter);

    const token = `header.${payload}.signature`;
    expect(isTokenExpired(token)).toBe(false);
    expect(isTokenExpiringSoon(token, 300)).toBe(false);
    expect(isTokenExpiringSoon(token, 900)).toBe(true);
  },
);

it.each([
  ["default", axios],
  ["custom", apiClient],
])(
  "rejects a stale 401 without refreshing a newer login in the %s client",
  async (_name, client) => {
    const storage = new Map([
      ["access_token", "old-access"],
      ["refresh_token", "old-refresh"],
    ]);
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => storage.get(key) ?? null,
    });
    vi.stubGlobal("crypto", webcrypto);

    await expect(
      client.get("/test", {
        adapter: async (config) => {
          expect(config.headers.get("Authorization")).toBe("Bearer old-access");
          storage.set("access_token", "new-access");
          storage.set("refresh_token", "different-login");
          throw new AxiosError(
            "Old request rejected",
            undefined,
            config,
            undefined,
            {
              config,
              data: null,
              headers: {},
              status: 401,
              statusText: "Unauthorized",
            },
          );
        },
      }),
    ).rejects.toThrow("Old request rejected");
    expect(refreshSessionForApi).not.toHaveBeenCalled();
  },
);

it.each([
  ["default", axios],
  ["custom", apiClient],
])(
  "replays a stale 401 once with a verified same-session rotation in the %s client",
  async (_name, client) => {
    const before = "old-access";
    const after = "new-access";
    const oldHash = createHash("sha256").update("old-refresh").digest("hex");
    const newHash = createHash("sha256").update("new-refresh").digest("hex");
    const accessHash = createHash("sha256").update(after).digest("hex");
    const storage = new Map([
      ["access_token", before],
      ["refresh_token", "old-refresh"],
    ]);
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => storage.get(key) ?? null,
    });
    vi.stubGlobal("crypto", webcrypto);

    let attempts = 0;
    const result = await client.get("/test", {
      adapter: async (config) => {
        attempts += 1;
        if (attempts === 1) {
          expect(config.headers.get("Authorization")).toBe(`Bearer ${before}`);
          storage.set("access_token", after);
          storage.set("refresh_token", "new-refresh");
          storage.set(
            "attune:refresh-rotation",
            `${oldHash}:${newHash}:${oldHash}:${accessHash}`,
          );
          throw new AxiosError("Expired", undefined, config, undefined, {
            config,
            data: null,
            headers: {},
            status: 401,
            statusText: "Unauthorized",
          });
        }
        expect(config.headers.get("Authorization")).toBe(`Bearer ${after}`);
        return {
          config,
          data: "retried",
          headers: {},
          status: 200,
          statusText: "OK",
        };
      },
    });
    expect(result.data).toBe("retried");
    expect(attempts).toBe(2);
    expect(refreshSessionForApi).not.toHaveBeenCalled();
  },
);
