import type {
  AxiosError,
  AxiosInstance,
  InternalAxiosRequestConfig,
} from "axios";
import {
  isCurrentBrowserSession,
  isSameBrowserSession,
  readBrowserSession,
  refreshSessionForApi,
  type BrowserSession,
} from "./session-refresh";

type RetryConfig = InternalAxiosRequestConfig & { _retry?: number };

export function configureApiAuthentication(client: AxiosInstance): void {
  const requests = new WeakMap<InternalAxiosRequestConfig, BrowserSession>();
  const retries = new Map<number, BrowserSession>();
  let nextRetry = 0;

  client.interceptors.request.use((config: RetryConfig) => {
    const session = readBrowserSession();
    if (config._retry) {
      // Keep the authorized retry bearer pinned through dispatch, even if a
      // different session was installed after the response handler ran.
      const expected = retries.get(config._retry);
      if (!expected || !isCurrentBrowserSession(expected)) {
        throw new Error("Session changed before retry");
      }
    } else if (session.access) {
      config.headers.set("Authorization", `Bearer ${session.access}`);
    }
    requests.set(config, session);
    return config;
  });

  client.interceptors.response.use(
    (response) => response,
    async (error: AxiosError & { isAuthorizationError?: boolean }) => {
      const request = error.config as RetryConfig | undefined;
      const original = request && requests.get(request);
      if (
        error.response?.status === 401 &&
        request &&
        original &&
        !request._retry
      ) {
        let current = readBrowserSession();
        if (isCurrentBrowserSession(original)) {
          const refreshed = await refreshSessionForApi().catch(() => null);
          current = readBrowserSession();
          if (!refreshed && isCurrentBrowserSession(original)) throw error;
        }

        const access = current.access;
        if (
          !access ||
          !(await isSameBrowserSession(original, current)) ||
          !isCurrentBrowserSession(current)
        ) {
          throw error;
        }
        const retry = ++nextRetry;
        request._retry = retry;
        request.headers.set("Authorization", `Bearer ${access}`);
        retries.set(retry, current);
        try {
          return await client(request);
        } finally {
          retries.delete(retry);
        }
      }

      if (error.response?.status === 403) {
        error.isAuthorizationError = true;
        console.warn(
          "Access forbidden - insufficient permissions for this resource",
        );
      }
      throw error;
    },
  );
}
