import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  WebSocketProvider,
  useEntityNotifications,
  type NotificationHandler,
} from "./WebSocketContext";
import { refreshSession, requireSignInForSession } from "@/lib/session-refresh";

vi.mock("@/lib/session-refresh", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/lib/session-refresh")>()),
  refreshSession: vi.fn(),
  requireSignInForSession: vi.fn(),
}));

class TestSocket {
  static readonly CONNECTING = 0;
  static readonly OPEN = 1;
  static readonly CLOSING = 2;
  static readonly CLOSED = 3;
  static instances: TestSocket[] = [];

  readyState = TestSocket.CONNECTING;
  onopen?: () => void;
  onclose?: (event: CloseEvent) => void;
  onmessage?: (event: MessageEvent) => void;
  send = vi.fn();
  close = vi.fn(() => {
    this.readyState = TestSocket.CLOSING;
  });

  constructor(
    readonly url: string,
    readonly protocols: string[],
  ) {
    TestSocket.instances.push(this);
  }

  open() {
    this.readyState = TestSocket.OPEN;
    this.onopen?.();
  }

  finishClose() {
    this.readyState = TestSocket.CLOSED;
    this.onclose?.(new CloseEvent("close", { code: 1006 }));
  }

  notify() {
    this.onmessage?.(
      new MessageEvent("message", { data: JSON.stringify(notification) }),
    );
  }
}

const notification = {
  type: "notification",
  notification_type: "execution_status_changed",
  entity_type: "execution",
  entity_id: 42,
  payload: {},
  timestamp: "2026-01-01T00:00:00Z",
};

function accessToken(expiresInSeconds: number) {
  const exp = Math.floor(Date.now() / 1000) + expiresInSeconds;
  return `header.${btoa(JSON.stringify({ exp }))}.signature`;
}

function Subscriber({
  onNotification,
}: {
  onNotification: NotificationHandler;
}) {
  const { connected } = useEntityNotifications("execution", onNotification);
  return <div>{connected ? "Connected" : "Disconnected"}</div>;
}

function renderProvider({ autoConnect = true } = {}) {
  const onNotification = vi.fn();
  const view = render(
    <WebSocketProvider
      autoConnect={autoConnect}
      reconnectInterval={1000}
      maxReconnectAttempts={1}
    >
      <Subscriber onNotification={onNotification} />
    </WebSocketProvider>,
  );
  return { ...view, onNotification };
}

function setVisibility(visibility: DocumentVisibilityState) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: visibility,
  });
  act(() => document.dispatchEvent(new Event("visibilitychange")));
}

function pageTransition(type: "pagehide" | "pageshow", persisted: boolean) {
  act(() => window.dispatchEvent(new PageTransitionEvent(type, { persisted })));
}

beforeEach(() => {
  const storage = new Map<string, string>();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  });
  TestSocket.instances = [];
  vi.stubGlobal("WebSocket", TestSocket);
  vi.useFakeTimers();
  localStorage.setItem("access_token", accessToken(300));
  setVisibility("visible");
});

afterEach(() => {
  cleanup();
  Reflect.deleteProperty(document, "visibilityState");
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});

describe("WebSocket page lifecycle", () => {
  it("replaces a socket that still looks open on foregrounding and restores notification delivery", () => {
    const { onNotification } = renderProvider();
    const [original] = TestSocket.instances;
    act(() => original.open());
    expect(screen.getByText("Connected")).toBeInTheDocument();

    setVisibility("hidden");
    expect(original.close).not.toHaveBeenCalled();
    setVisibility("visible");
    setVisibility("visible");
    expect(TestSocket.instances).toHaveLength(2);
    expect(original.close).toHaveBeenCalledOnce();
    expect(screen.getByText("Disconnected")).toBeInTheDocument();

    const replacement = TestSocket.instances[1];
    act(() => {
      replacement.open();
      original.finishClose();
      original.notify();
      replacement.notify();
      vi.advanceTimersByTime(2000);
    });

    expect(screen.getByText("Connected")).toBeInTheDocument();
    expect(TestSocket.instances).toHaveLength(2);
    expect(
      replacement.send.mock.calls.map(([data]) => JSON.parse(data)),
    ).toEqual([{ type: "subscribe", filter: "entity_type:execution" }]);
    expect(onNotification).toHaveBeenCalledExactlyOnceWith(notification);
  });

  it("resumes immediately after retry exhaustion and cancels pending background retries", () => {
    renderProvider();
    setVisibility("hidden");
    act(() => {
      TestSocket.instances[0].finishClose();
      vi.advanceTimersByTime(1000);
      TestSocket.instances[1].finishClose();
      vi.advanceTimersByTime(2000);
    });
    expect(TestSocket.instances).toHaveLength(2);

    setVisibility("visible");
    expect(TestSocket.instances).toHaveLength(3);
    setVisibility("hidden");
    act(() => TestSocket.instances[2].finishClose());
    expect(vi.getTimerCount()).toBe(1);

    setVisibility("visible");
    expect(vi.getTimerCount()).toBe(0);
    act(() => vi.advanceTimersByTime(2000));
    expect(TestSocket.instances).toHaveLength(4);
  });

  it("retires an in-flight handshake on pagehide and reconnects once on history restoration", () => {
    const { unmount } = renderProvider();
    const [original] = TestSocket.instances;
    pageTransition("pageshow", false);
    expect(TestSocket.instances).toHaveLength(1);

    pageTransition("pagehide", true);
    expect(original.close).toHaveBeenCalledOnce();
    act(() => {
      original.open();
      original.finishClose();
      vi.advanceTimersByTime(2000);
    });
    expect(screen.getByText("Disconnected")).toBeInTheDocument();
    expect(TestSocket.instances).toHaveLength(1);

    pageTransition("pageshow", true);
    expect(TestSocket.instances).toHaveLength(2);
    unmount();
    expect(TestSocket.instances[1].close).toHaveBeenCalledOnce();
    setVisibility("hidden");
    setVisibility("visible");
    pageTransition("pageshow", true);
    expect(TestSocket.instances).toHaveLength(2);
  });

  it("uses the refreshed token to reconnect after sleeping past access-token expiry", async () => {
    const refreshedToken = accessToken(600);
    vi.mocked(refreshSession).mockImplementation(async () => {
      localStorage.setItem("access_token", refreshedToken);
      window.dispatchEvent(new Event("auth:token-changed"));
      return refreshedToken;
    });
    localStorage.setItem("refresh_token", "test-refresh-token");
    renderProvider();

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + 301_000);
    setVisibility("visible");
    await act(async () => {});

    expect(refreshSession).toHaveBeenCalledOnce();
    expect(TestSocket.instances).toHaveLength(2);
    expect(TestSocket.instances[1].protocols).toEqual([
      "attune.v1",
      `attune.jwt.${refreshedToken}`,
    ]);
  });

  it("backs off and stops when successful rotations still look expired", async () => {
    const refresh = vi.mocked(refreshSession);
    let expiry = -10;
    refresh.mockImplementation(async () => {
      const token = accessToken(expiry--);
      localStorage.setItem("access_token", token);
      window.dispatchEvent(new Event("auth:token-changed"));
      return token;
    });
    localStorage.setItem("refresh_token", "test-refresh-token");
    localStorage.setItem("access_token", accessToken(-1));
    renderProvider();

    await act(async () => {});
    expect(refresh).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(1);
    act(() =>
      window.dispatchEvent(
        new StorageEvent("storage", { key: "access_token" }),
      ),
    );
    expect(refresh).toHaveBeenCalledOnce();

    await act(() => vi.advanceTimersByTimeAsync(1000));
    act(() =>
      window.dispatchEvent(
        new StorageEvent("storage", { key: "access_token" }),
      ),
    );
    expect(refresh).toHaveBeenCalledTimes(2);
    expect(vi.getTimerCount()).toBe(0);
    expect(TestSocket.instances).toHaveLength(0);

    const freshToken = accessToken(600);
    refresh.mockImplementationOnce(async () => {
      localStorage.setItem("access_token", freshToken);
      return freshToken;
    });
    localStorage.setItem("access_token", accessToken(-100));
    localStorage.setItem("refresh_token", "different-login");
    act(() =>
      window.dispatchEvent(
        new StorageEvent("storage", { key: "access_token" }),
      ),
    );
    await act(async () => {
      await vi.waitFor(() => expect(refresh).toHaveBeenCalledTimes(3));
    });
    expect(TestSocket.instances).toHaveLength(1);
  });

  it("offers sign-in without ending the session or retrying after losing the response", async () => {
    const refresh = vi.mocked(refreshSession);
    refresh.mockRejectedValue(new Error("response lost"));
    localStorage.setItem("refresh_token", "test-refresh-token");
    localStorage.setItem("access_token", accessToken(-1));
    renderProvider();

    await act(async () => {});
    expect(refresh).toHaveBeenCalledOnce();
    expect(vi.getTimerCount()).toBe(0);
    expect(requireSignInForSession).not.toHaveBeenCalled();
    act(() => window.dispatchEvent(new Event("online")));
    expect(refresh).toHaveBeenCalledOnce();
    act(() => screen.getByRole("button", { name: "Sign in again" }).click());
    expect(requireSignInForSession).toHaveBeenCalledWith(
      expect.objectContaining({ refresh: "test-refresh-token" }),
    );

    localStorage.setItem("access_token", accessToken(600));
    localStorage.setItem("refresh_token", "new-login");
    act(() => window.dispatchEvent(new Event("auth:token-changed")));
    expect(screen.queryByRole("button", { name: "Sign in again" })).toBeNull();
  });

  it("keeps the replacement socket when a retired provider effect completes its refresh", async () => {
    localStorage.setItem("refresh_token", "test-refresh-token");
    localStorage.setItem("access_token", accessToken(-1));
    let completeRefresh!: (token: string) => void;
    vi.mocked(refreshSession).mockImplementation(
      () =>
        new Promise((resolve) => {
          completeRefresh = resolve;
        }),
    );
    const { rerender } = renderProvider();

    const replacementToken = accessToken(600);
    localStorage.setItem("access_token", replacementToken);
    rerender(
      <WebSocketProvider url="ws://replacement.test">
        <Subscriber onNotification={vi.fn()} />
      </WebSocketProvider>,
    );
    const [replacement] = TestSocket.instances;
    await act(async () => completeRefresh(accessToken(300)));

    expect(replacement.close).not.toHaveBeenCalled();
    expect(TestSocket.instances).toEqual([replacement]);
  });

  it("waits for network recovery before refreshing an expired token offline", async () => {
    const online = vi.spyOn(navigator, "onLine", "get").mockReturnValue(false);
    try {
      localStorage.setItem("access_token", accessToken(-1));
      localStorage.setItem("refresh_token", "test-refresh-token");
      const fresh = accessToken(600);
      vi.mocked(refreshSession).mockImplementation(async () => {
        localStorage.setItem("access_token", fresh);
        return fresh;
      });
      renderProvider();
      expect(refreshSession).not.toHaveBeenCalled();
      expect(requireSignInForSession).not.toHaveBeenCalled();

      online.mockReturnValue(true);
      await act(async () => {
        window.dispatchEvent(new Event("online"));
      });

      expect(refreshSession).toHaveBeenCalledOnce();
      expect(TestSocket.instances).toHaveLength(1);
    } finally {
      online.mockRestore();
    }
  });

  it("defers sign-in recovery while the page is away", async () => {
    localStorage.setItem("access_token", accessToken(-1));
    localStorage.setItem("refresh_token", "test-refresh-token");
    let rejectRefresh!: (error: Error) => void;
    vi.mocked(refreshSession)
      .mockImplementationOnce(
        () =>
          new Promise((_resolve, reject) => {
            rejectRefresh = reject;
          }),
      )
      .mockRejectedValueOnce(new Error("Sign in again"));
    renderProvider();
    pageTransition("pagehide", true);
    await act(async () => rejectRefresh(new Error("response lost")));
    expect(screen.queryByRole("button", { name: "Sign in again" })).toBeNull();

    pageTransition("pageshow", true);
    await act(async () => {});
    expect(screen.getByRole("button", { name: "Sign in again" })).toBeVisible();
    expect(requireSignInForSession).not.toHaveBeenCalled();
  });

  it.each(["disabled", "signed out"])(
    "does not connect on return when %s",
    (state) => {
      if (state === "signed out") localStorage.removeItem("access_token");
      renderProvider({ autoConnect: state !== "disabled" });
      setVisibility("hidden");
      setVisibility("visible");
      pageTransition("pageshow", true);
      expect(TestSocket.instances).toHaveLength(0);
    },
  );
});
