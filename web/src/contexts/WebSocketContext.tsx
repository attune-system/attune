/* eslint-disable react-refresh/only-export-components -- exporting hooks alongside WebSocketProvider is standard React pattern */
import {
  createContext,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  useCallback,
  ReactNode,
} from "react";
import { isTokenExpired } from "@/lib/api-wrapper";
import {
  isCurrentBrowserSession,
  isSameBrowserSession,
  readBrowserSession,
  refreshSession,
  requireSignInForSession,
  type BrowserSession,
} from "@/lib/session-refresh";
import { safeErrorSummary } from "@/lib/safe-error-summary";

export interface Notification {
  notification_type: string;
  entity_type: string;
  entity_id: number;
  user_id?: number;
  payload: unknown;
  timestamp: string;
}

export type NotificationHandler = (notification: Notification) => void;

interface WebSocketContextValue {
  connected: boolean;
  subscribe: (filter: string, handler: NotificationHandler) => void;
  unsubscribe: (filter: string, handler: NotificationHandler) => void;
}

const WebSocketContext = createContext<WebSocketContextValue | null>(null);

interface WebSocketProviderProps {
  children: ReactNode;
  url?: string;
  autoConnect?: boolean;
  reconnectInterval?: number;
  maxReconnectAttempts?: number;
}

/**
 * WebSocketProvider maintains a single WebSocket connection for the entire application.
 *
 * **Authentication:** the notifier service requires a JWT on connect. Browser
 * WebSocket clients cannot set an `Authorization` header, so the access token
 * from `localStorage` is sent as a secondary `Sec-WebSocket-Protocol` value.
 * The provider waits for a token before connecting. It reopens the socket
 * with the current token on session changes and when the page resumes.
 */
export function WebSocketProvider({
  children,
  url: providedUrl,
  autoConnect = true,
  reconnectInterval = 5000,
  maxReconnectAttempts = 10,
}: WebSocketProviderProps) {
  // Construct WebSocket URL from base (add /ws path if not present)
  // Priority: explicit prop > env var > runtime config > derive from current origin via /ws/ proxy
  const baseUrl = (() => {
    if (providedUrl) return providedUrl;
    if (import.meta.env.VITE_WS_URL) return import.meta.env.VITE_WS_URL;
    const runtimeWs = window.__ATTUNE_RUNTIME_CONFIG__?.wsUrl;
    if (runtimeWs) return runtimeWs;
    // Derive from current page origin — nginx proxies /ws/ to the notifier
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${window.location.host}/ws`;
  })();
  const url = baseUrl.endsWith("/ws") ? baseUrl : `${baseUrl}/ws`;

  const [connected, setConnected] = useState(false);
  const [signIn, setSignIn] = useState<(() => void) | null>(null);
  const wsRef = useRef<WebSocket | null>(null);
  // Map of filter -> Set of handlers
  const subscriptionsRef = useRef<Map<string, Set<NotificationHandler>>>(
    new Map(),
  );

  const subscribe = useCallback(
    (filter: string, handler: NotificationHandler) => {
      // Add handler to the set for this filter
      if (!subscriptionsRef.current.has(filter)) {
        subscriptionsRef.current.set(filter, new Set());
      }
      const handlers = subscriptionsRef.current.get(filter)!;
      const hadHandlers = handlers.size > 0;
      handlers.add(handler);

      // Only send subscribe message if this is the first handler for this filter
      if (!hadHandlers && wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send(
          JSON.stringify({
            type: "subscribe",
            filter,
          }),
        );
      }
    },
    [],
  );

  const unsubscribe = useCallback(
    (filter: string, handler: NotificationHandler) => {
      const handlers = subscriptionsRef.current.get(filter);
      if (!handlers) return;

      handlers.delete(handler);

      // If no more handlers for this filter, unsubscribe from the server
      if (handlers.size === 0) {
        subscriptionsRef.current.delete(filter);

        if (wsRef.current?.readyState === WebSocket.OPEN) {
          wsRef.current.send(
            JSON.stringify({
              type: "unsubscribe",
              filter,
            }),
          );
        }
      }
    },
    [],
  );

  useEffect(() => {
    if (!autoConnect) return;

    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    let retryAttempts = 0;
    let wasHidden = document.visibilityState === "hidden";
    let pageAway = false;
    let disposed = false;
    let refreshing = false;
    let expiredRotation: BrowserSession | undefined;
    let failedSession: BrowserSession | undefined;

    function scheduleReconnect() {
      if (
        disposed ||
        pageAway ||
        retryTimer !== undefined ||
        retryAttempts >= maxReconnectAttempts
      ) {
        return;
      }

      retryAttempts += 1;
      const delay = Math.min(reconnectInterval * retryAttempts, 30000);
      retryTimer = setTimeout(() => {
        retryTimer = undefined;
        connect();
      }, delay);
    }

    function connect() {
      if (disposed || pageAway || wsRef.current) return;

      if (failedSession) {
        if (isCurrentBrowserSession(failedSession)) return;
        failedSession = undefined;
        setSignIn(null);
      }

      const session = readBrowserSession();
      const token = session.access;
      if (!token) return;

      // A backgrounded browser may miss the proactive refresh timer entirely.
      // Use the same single-flight rotation as the API client when back in view.
      if (!wasHidden && isTokenExpired(token) && session.refresh) {
        if (refreshing || navigator.onLine === false) return;
        refreshing = true;
        void refreshSession().then(
          (access) => {
            refreshing = false;
            if (disposed || pageAway) return;
            const current = readBrowserSession();
            if (!current.access) return;
            if (access !== current.access) {
              reconnect();
              return;
            }
            if (isTokenExpired(current.access)) {
              expiredRotation = current;
              scheduleReconnect();
            } else {
              connect();
            }
          },
          () => {
            refreshing = false;
            if (disposed || pageAway) return;
            if (isCurrentBrowserSession(session)) {
              failedSession = session;
              setSignIn(() => () => requireSignInForSession(session));
            } else {
              reconnect();
            }
          },
        );
        return;
      }

      let ws: WebSocket;
      try {
        ws = new WebSocket(url, ["attune.v1", `attune.jwt.${token}`]);
      } catch (error) {
        console.error(
          "[WebSocket] Failed to connect:",
          safeErrorSummary(error),
        );
        scheduleReconnect();
        return;
      }
      wsRef.current = ws;

      ws.onopen = () => {
        if (wsRef.current !== ws) return;
        setConnected(true);
        retryAttempts = 0;

        subscriptionsRef.current.forEach((_, filter) => {
          ws.send(JSON.stringify({ type: "subscribe", filter }));
        });
      };

      ws.onmessage = (event) => {
        if (wsRef.current !== ws) return;
        try {
          const message = JSON.parse(event.data);
          if (!message.notification_type) return;

          const notification = message as Notification;
          const filter = `entity_type:${notification.entity_type}`;
          subscriptionsRef.current.get(filter)?.forEach((handler) => {
            try {
              handler(notification);
            } catch (error) {
              console.error(
                "[WebSocket] Handler error:",
                safeErrorSummary(error),
              );
            }
          });
        } catch (error) {
          console.error(
            "[WebSocket] Failed to parse message:",
            safeErrorSummary(error),
          );
        }
      };

      ws.onerror = (error) => {
        if (wsRef.current !== ws) return;
        console.error("[WebSocket] Error:", safeErrorSummary(error));
      };

      ws.onclose = (event) => {
        if (wsRef.current !== ws) return;
        wsRef.current = null;
        setConnected(false);

        if (event.code === 1008) {
          console.warn(
            "[WebSocket] Connection closed with policy violation (likely auth failure)",
          );
        }
        scheduleReconnect();
      };
    }

    function disconnect() {
      clearTimeout(retryTimer);
      retryTimer = undefined;

      // Retire the socket before closing it so late events cannot affect its
      // replacement. This also closes handshakes suspended in CONNECTING.
      const ws = wsRef.current;
      wsRef.current = null;
      if (
        ws?.readyState === WebSocket.OPEN ||
        ws?.readyState === WebSocket.CONNECTING
      ) {
        ws.close(1000, "Client disconnecting");
      }
      setConnected(false);
    }

    function reconnect() {
      disconnect();
      retryAttempts = 0;
      expiredRotation = undefined;
      connect();
    }

    function handleTokenChanged() {
      // The refresh completion owns this reconnect, including its retry budget.
      if (refreshing) return;
      const current = readBrowserSession();
      if (expiredRotation && current.access && isTokenExpired(current.access)) {
        const expired = expiredRotation;
        if (isCurrentBrowserSession(expired)) return;
        void isSameBrowserSession(expired, current).then((sameSession) => {
          if (
            !sameSession &&
            !disposed &&
            expiredRotation === expired &&
            isCurrentBrowserSession(current)
          ) {
            reconnect();
          }
        });
        return;
      }
      reconnect();
    }

    function handleStorage(event: StorageEvent) {
      if (event.key === "access_token" || event.key === null)
        handleTokenChanged();
    }

    function handleVisibilityChange() {
      const hidden = document.visibilityState === "hidden";
      const resumed = wasHidden && !hidden;
      wasHidden = hidden;
      if (resumed && !pageAway) {
        // A suspended transport can still report OPEN after losing its network.
        reconnect();
      }
    }

    function handlePageHide() {
      pageAway = true;
      disconnect();
    }

    function handlePageShow(event: PageTransitionEvent) {
      if (!pageAway && !event.persisted) return;
      pageAway = false;
      wasHidden = document.visibilityState === "hidden";
      if (!wasHidden) reconnect();
    }

    function handleOnline() {
      if (!pageAway && !wasHidden && !refreshing && !wsRef.current) reconnect();
    }

    window.addEventListener("online", handleOnline);
    window.addEventListener("storage", handleStorage);
    window.addEventListener("auth:token-changed", handleTokenChanged);
    document.addEventListener("visibilitychange", handleVisibilityChange);
    window.addEventListener("pagehide", handlePageHide);
    window.addEventListener("pageshow", handlePageShow);
    connect();

    return () => {
      disposed = true;
      setSignIn(null);
      window.removeEventListener("online", handleOnline);
      window.removeEventListener("storage", handleStorage);
      window.removeEventListener("auth:token-changed", handleTokenChanged);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      window.removeEventListener("pagehide", handlePageHide);
      window.removeEventListener("pageshow", handlePageShow);
      disconnect();
    };
  }, [autoConnect, maxReconnectAttempts, reconnectInterval, url]);

  const value: WebSocketContextValue = {
    connected,
    subscribe,
    unsubscribe,
  };

  return (
    <WebSocketContext.Provider value={value}>
      {signIn && (
        <div className="flex items-center justify-center gap-3 bg-amber-50 px-4 py-2 text-sm text-amber-950">
          <span role="status">
            Live notifications paused. Sign in again to reconnect.
          </span>
          <button
            type="button"
            className="font-medium underline"
            onClick={signIn}
          >
            Sign in again
          </button>
        </div>
      )}
      {children}
    </WebSocketContext.Provider>
  );
}

export function useWebSocketContext(): WebSocketContextValue {
  const context = useContext(WebSocketContext);
  if (!context) {
    throw new Error(
      "useWebSocketContext must be used within WebSocketProvider",
    );
  }
  return context;
}

/**
 * Hook for subscribing to specific entity type notifications
 * Uses the shared WebSocket connection from context
 *
 * @example
 * // Subscribe to all execution updates
 * useEntityNotifications('execution', () => {
 *   queryClient.invalidateQueries(['executions']);
 * });
 */
export function useEntityNotifications(
  entityType: string,
  onNotification: NotificationHandler,
  enabled = true,
) {
  const { connected, subscribe, unsubscribe } = useWebSocketContext();

  // Stable reference to the handler — updated on every render via effect
  const handlerRef = useRef(onNotification);

  // Update ref when handler changes (but don't cause re-subscription)
  useEffect(() => {
    handlerRef.current = onNotification;
  }, [onNotification]);

  // Create a stable wrapper function once via useMemo (no ref access during render)
  const stableHandler = useMemo<NotificationHandler>(
    () => (notification) => {
      handlerRef.current(notification);
    },
    [], // intentionally empty — handlerRef is stable
  );

  useEffect(() => {
    if (!enabled) return;

    const filter = `entity_type:${entityType}`;

    subscribe(filter, stableHandler);

    return () => {
      unsubscribe(filter, stableHandler);
    };
  }, [enabled, entityType, subscribe, unsubscribe, stableHandler]);

  return { connected };
}
