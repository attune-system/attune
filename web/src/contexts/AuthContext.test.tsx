import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { AuthProvider, useAuth } from "./AuthContext";

const getCurrentUser = vi.hoisted(() => vi.fn());
const post = vi.hoisted(() => vi.fn());
vi.mock("@/api", () => ({ AuthService: { getCurrentUser } }));
vi.mock("axios", () => ({ default: { create: () => ({ post }) } }));
vi.mock("@/lib/api-wrapper", () => ({
  startTokenRefreshMonitor: vi.fn(),
  stopTokenRefreshMonitor: vi.fn(),
}));

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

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

it.each([true, false])(
  "revokes the stored credential before navigating (secure context: %s)",
  async (secure) => {
    const location = { href: "" };
    vi.stubGlobal("window", { ...window, isSecureContext: secure, location });
    const storage = new Map([
      ["access_token", "access"],
      ["refresh_token", "refresh"],
    ]);
    vi.stubGlobal("localStorage", {
      getItem: (key: string) => storage.get(key) ?? null,
      removeItem: (key: string) => storage.delete(key),
    });
    getCurrentUser.mockResolvedValueOnce({ data: { login: "current-user" } });
    post.mockResolvedValueOnce({});
    const submit = vi
      .spyOn(HTMLFormElement.prototype, "submit")
      .mockImplementation(function (this: HTMLFormElement) {
        expect(this.method).toBe("post");
        expect(this.getAttribute("action")).toBe("/auth/logout");
        expect(storage.size).toBe(0);
      });

    function SignOut() {
      const { isAuthenticated, logout } = useAuth();
      return isAuthenticated ? (
        <button onClick={() => void logout()}>Sign out</button>
      ) : null;
    }

    render(
      <AuthProvider>
        <SignOut />
      </AuthProvider>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Sign out" }));

    if (secure) {
      await waitFor(() => expect(submit).toHaveBeenCalledOnce(), {
        container: document.body,
      });
      expect(location.href).toBe("");
    } else {
      await waitFor(() => expect(location.href).toBe("/login"), {
        container: document.body,
      });
      expect(submit).not.toHaveBeenCalled();
      expect(storage.size).toBe(0);
    }
    expect(post).toHaveBeenCalledWith("/auth/session/logout", {
      refresh_token: "refresh",
    });
  },
);
