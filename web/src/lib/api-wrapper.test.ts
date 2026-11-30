import { Buffer } from "node:buffer";
import axios, { AxiosError } from "axios";
import { afterEach, beforeAll, expect, it, vi } from "vitest";
import { apiClient } from "./api-client";
import {
  configureAxiosDefaults,
  isTokenExpired,
  isTokenExpiringSoon,
} from "./api-wrapper";
import { refreshSessionForApi } from "./session-refresh";

vi.mock("./session-refresh", () => ({ refreshSessionForApi: vi.fn() }));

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
    let token = "old-access";
    vi.stubGlobal("localStorage", { getItem: () => token });

    await expect(
      client.get("/test", {
        adapter: async (config) => {
          expect(config.headers.get("Authorization")).toBe("Bearer old-access");
          token = "new-access";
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
