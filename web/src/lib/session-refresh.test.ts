import { webcrypto } from "node:crypto";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const post = vi.hoisted(() => vi.fn());
vi.mock("axios", () => ({ default: { create: () => ({ post }) } }));
import {
  refreshSession,
  refreshSessionForApi,
  requireSignInForSession,
  revokeBrowserSession,
} from "./session-refresh";
beforeEach(() => {
  const values = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => values.set(key, value),
    clear: () => values.clear(),
    removeItem: (key: string) => values.delete(key),
  });
  vi.stubGlobal("crypto", webcrypto);
  let waiting: Promise<unknown> = Promise.resolve();
  vi.stubGlobal("navigator", {
    locks: {
      request: (_name: string, callback: () => Promise<string>) => {
        const result = waiting.then(callback);
        waiting = result.catch(() => {});
        return result;
      },
    },
  });
  post.mockReset();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.unstubAllEnvs();
});

it("shares one rotation across concurrent API and proactive callers", async () => {
  localStorage.setItem("refresh_token", "old");
  post.mockResolvedValue({
    data: { data: { access_token: "access", refresh_token: "next" } },
  });
  expect(await Promise.all([refreshSession(), refreshSession()])).toEqual([
    "access",
    "access",
  ]);
  expect(post).toHaveBeenCalledTimes(1);
  expect(localStorage.getItem("refresh_token")).toBe("next");
});
it("does not restore a session cleared during refresh", async () => {
  localStorage.setItem("refresh_token", "old");
  let resolve!: (v: unknown) => void;
  post.mockImplementation(
    () =>
      new Promise((r) => {
        resolve = r;
      }),
  );
  const pending = refreshSession();
  // In environments with Web Locks the request begins asynchronously.
  await vi.waitFor(() => expect(post).toHaveBeenCalledTimes(1));
  localStorage.clear();
  resolve({
    data: { data: { access_token: "access", refresh_token: "next" } },
  });
  await expect(pending).rejects.toThrow("Session changed");
  expect(localStorage.getItem("refresh_token")).toBeNull();
});

it("fails closed across independent tabs without Web Locks before sending either refresh", async () => {
  vi.stubGlobal("navigator", {});
  localStorage.setItem("refresh_token", "old");
  vi.resetModules();
  const tab1 = await import("./session-refresh");
  vi.resetModules();
  const tab2 = await import("./session-refresh");
  const results = await Promise.allSettled([
    tab1.refreshSession(),
    tab2.refreshSession(),
  ]);
  expect(results.map((r) => r.status)).toEqual(["rejected", "rejected"]);
  expect(post).not.toHaveBeenCalled();
});
it("uses the configured API origin for logout and retains credentials on failure", async () => {
  vi.stubEnv("VITE_API_BASE_URL", "https://api.example.test");
  localStorage.setItem("refresh_token", "old");
  post.mockRejectedValue(new Error("offline"));
  await expect(revokeBrowserSession()).rejects.toThrow("retry signing out");
  expect(post).toHaveBeenCalledWith(
    "https://api.example.test/auth/session/logout",
    { refresh_token: "old" },
  );
  expect(localStorage.getItem("refresh_token")).toBe("old");
  vi.unstubAllEnvs();
});

it("sends an expired session on an insecure origin directly to sign-in", () => {
  const setItem = vi.fn();
  vi.stubGlobal("window", { location: { pathname: "/executions", href: "" } });
  vi.stubGlobal("sessionStorage", { setItem });
  localStorage.setItem("access_token", "expired");
  localStorage.setItem("refresh_token", "unusable");

  requireSignInForSession({
    access: "expired",
    refresh: "unusable",
    rotation: null,
  });

  expect(window.location.href).toBe("/login");
  expect(setItem).toHaveBeenCalledWith("redirect_after_login", "/executions");
  expect(localStorage.getItem("access_token")).toBeNull();
  expect(localStorage.getItem("refresh_token")).toBeNull();
  expect(post).not.toHaveBeenCalled();
});

it("submits cookie logout when a refresh times out before the server handles it", async () => {
  const setItem = vi.fn();
  const form = { method: "", action: "", submit: vi.fn(), remove: vi.fn() };
  vi.stubGlobal("window", {
    isSecureContext: true,
    location: { pathname: "/executions", href: "" },
  });
  vi.stubGlobal("document", {
    createElement: vi.fn(() => form),
    body: { append: vi.fn() },
  });
  vi.stubGlobal("sessionStorage", { setItem });
  localStorage.setItem("access_token", "expired-access");
  localStorage.setItem("refresh_token", "active-refresh");
  post.mockRejectedValueOnce(new Error("Refresh timed out"));

  await expect(refreshSessionForApi()).rejects.toThrow("Refresh timed out");

  expect(post).toHaveBeenCalledWith("/auth/refresh", {
    refresh_token: "active-refresh",
  });
  expect(form).toMatchObject({ method: "POST", action: "/auth/logout" });
  expect(form.submit).toHaveBeenCalledOnce();
  expect(window.location.href).toBe("");
  expect(setItem).toHaveBeenCalledWith("redirect_after_login", "/executions");
  expect(localStorage.getItem("refresh_token")).toBeNull();
});

it("shares a completed rotation with another tab waiting for the same credential", async () => {
  vi.resetModules();
  const otherTab = await import("./session-refresh");
  localStorage.setItem("refresh_token", "old");
  post.mockResolvedValue({
    data: { data: { access_token: "access", refresh_token: "next" } },
  });

  expect(
    await Promise.all([refreshSession(), otherTab.refreshSession()]),
  ).toEqual(["access", "access"]);
  expect(post).toHaveBeenCalledOnce();
});

it("preserves a newer login when a stale refresh fails and rotates it independently", async () => {
  localStorage.setItem("access_token", "old-access");
  localStorage.setItem("refresh_token", "old-refresh");
  let rejectOld!: (error: Error) => void;
  post.mockImplementationOnce(
    () =>
      new Promise((_resolve, reject) => {
        rejectOld = reject;
      }),
  );
  const oldSocket = refreshSession();
  const oldApi = refreshSessionForApi();
  await vi.waitFor(() => expect(post).toHaveBeenCalledOnce());

  localStorage.setItem("access_token", "new-access");
  localStorage.setItem("refresh_token", "new-refresh");
  const newerRotation = refreshSession();
  expect(newerRotation).not.toBe(oldSocket);

  post.mockImplementationOnce(async () => {
    expect(localStorage.getItem("access_token")).toBe("new-access");
    expect(localStorage.getItem("refresh_token")).toBe("new-refresh");
    return {
      data: { data: { access_token: "rotated", refresh_token: "next" } },
    };
  });
  rejectOld(new Error("old refresh failed"));
  await expect(oldSocket).rejects.toThrow("old refresh failed");
  await expect(oldApi).rejects.toThrow("old refresh failed");
  await expect(newerRotation).resolves.toBe("rotated");
  expect(post.mock.calls.map(([, body]) => body.refresh_token)).toEqual([
    "old-refresh",
    "new-refresh",
  ]);
  expect(localStorage.getItem("refresh_token")).toBe("next");
});

it("does not resubmit a credential after losing the rotation response, even from another tab", async () => {
  localStorage.setItem("refresh_token", "whose-response-was-lost");
  post.mockRejectedValueOnce(new Error("connection lost"));
  await expect(refreshSession()).rejects.toThrow("connection lost");

  vi.resetModules();
  const otherTab = await import("./session-refresh");
  await expect(otherTab.refreshSession()).rejects.toThrow("Sign in again");
  expect(post).toHaveBeenCalledOnce();
});
