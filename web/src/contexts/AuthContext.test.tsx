import { render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AuthProvider, useAuth } from "./AuthContext";

const getCurrentUser = vi.hoisted(() => vi.fn());
vi.mock("@/api", () => ({ AuthService: { getCurrentUser } }));
vi.mock("@/lib/api-wrapper", () => ({
  startTokenRefreshMonitor: vi.fn(),
  stopTokenRefreshMonitor: vi.fn(),
}));

afterEach(() => vi.unstubAllGlobals());

function CurrentUser() {
  const { user, isLoading } = useAuth();
  return <p>{isLoading ? "Loading" : (user?.login ?? "Signed out")}</p>;
}

it("loads the current user when a stale user lookup fails after credentials change", async () => {
  const storage = new Map([
    ["access_token", "old-access"],
    ["refresh_token", "old-refresh"],
  ]);
  const removeItem = vi.fn((key: string) => storage.delete(key));
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => storage.get(key) ?? null,
    removeItem,
  });
  getCurrentUser.mockImplementationOnce(async () => {
    storage.set("access_token", "new-access");
    storage.set("refresh_token", "new-refresh");
    throw new Error("Old request failed");
  });
  getCurrentUser.mockResolvedValueOnce({ data: { login: "current-user" } });

  render(
    <AuthProvider>
      <CurrentUser />
    </AuthProvider>,
  );

  expect(await screen.findByText("current-user")).toBeInTheDocument();
  expect(getCurrentUser).toHaveBeenCalledTimes(2);
  expect(removeItem).not.toHaveBeenCalled();
});
