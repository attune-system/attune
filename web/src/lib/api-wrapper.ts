import { refreshSessionForApi } from "./session-refresh";
import axios, { type InternalAxiosRequestConfig } from "axios";

/**
 * This module configures the generated API client to properly handle token refresh
 * and authentication errors.
 *
 * Key features:
 * - Automatic token refresh when access token expires (via axios interceptor)
 * - Proactive token refresh before expiration (every 60 seconds check)
 * - Proper redirect to login on authentication failure
 * - Distinguishes between 401 (expired/invalid token) and 403 (insufficient permissions)
 *
 * Strategy:
 * Since the generated API client creates its own axios instances, we configure
 * axios defaults globally and ensure the OpenAPI client uses our configured instance.
 *
 * IMPORTANT: All refresh calls use `refreshClient` — a bare axios instance with
 * NO interceptors — to prevent infinite 401 retry loops when the refresh token
 * itself is expired or invalid.
 */

const API_BASE_URL = import.meta.env.VITE_API_BASE_URL || "";

// Read the expiry hint only. The server validates the JWT.
export function isTokenExpiringSoon(
  token: string,
  thresholdSeconds: number = 300,
): boolean {
  try {
    const parts = token.split(".");
    if (parts.length !== 3) return true;
    const base64 = parts[1].replace(/-/g, "+").replace(/_/g, "/");
    const bytes = Uint8Array.from(atob(base64), (char) => char.charCodeAt(0));
    const { exp } = JSON.parse(new TextDecoder().decode(bytes));
    return (
      !Number.isFinite(exp) ||
      exp - Math.floor(Date.now() / 1000) <= thresholdSeconds
    );
  } catch {
    return true;
  }
}

export function isTokenExpired(token: string): boolean {
  return isTokenExpiringSoon(token, 0);
}

// Helper to proactively refresh token if needed
export async function ensureValidToken(): Promise<void> {
  const token = localStorage.getItem("access_token");
  const refreshToken = localStorage.getItem("refresh_token");

  if (!token || !refreshToken) {
    return; // No tokens to refresh
  }

  // Refresh up to one minute before the token expires.
  if (isTokenExpiringSoon(token, 60)) {
    // The shared helper handles a failure for the current session.
    await refreshSessionForApi().catch(() => {});
  }
}

// Set up automatic token refresh check
let tokenCheckInterval: ReturnType<typeof setInterval> | null = null;

export function startTokenRefreshMonitor(): void {
  if (tokenCheckInterval) {
    return; // Already running
  }

  // Check token every 60 seconds
  tokenCheckInterval = setInterval(async () => {
    const token = localStorage.getItem("access_token");
    if (token && !isTokenExpired(token)) {
      await ensureValidToken();
    }
  }, 60000);

  // Also check immediately
  ensureValidToken();
}

export function stopTokenRefreshMonitor(): void {
  if (tokenCheckInterval) {
    clearInterval(tokenCheckInterval);
    tokenCheckInterval = null;
  }
}

// Configure axios defaults to apply to all instances
export function configureAxiosDefaults(): void {
  // Set default base URL
  if (API_BASE_URL) {
    axios.defaults.baseURL = API_BASE_URL;
  }

  // Set default headers
  axios.defaults.headers.common["Content-Type"] = "application/json";

  // Request interceptor — attach JWT to outgoing requests
  axios.interceptors.request.use(
    (config) => {
      const token = localStorage.getItem("access_token");
      if (token && config.headers) {
        config.headers.Authorization = `Bearer ${token}`;
      }
      return config;
    },
    (error) => {
      return Promise.reject(error);
    },
  );

  // Response interceptor — handle 401 with a single refresh attempt
  axios.interceptors.response.use(
    (response) => response,
    async (error) => {
      const originalRequest = error.config as InternalAxiosRequestConfig & {
        _retry?: boolean;
      };

      // Handle 401 Unauthorized — token expired or invalid
      if (
        error.response?.status === 401 &&
        originalRequest &&
        !originalRequest._retry
      ) {
        const token = localStorage.getItem("access_token");
        const authorization = token ? `Bearer ${token}` : undefined;
        if (
          (originalRequest.headers?.get("Authorization") ?? undefined) !==
          authorization
        ) {
          return Promise.reject(error);
        }
        originalRequest._retry = true;

        const refreshed = await refreshSessionForApi().catch(() => null);
        if (refreshed && refreshed === localStorage.getItem("access_token")) {
          originalRequest.headers.Authorization = `Bearer ${refreshed}`;
          return axios(originalRequest);
        }

        return Promise.reject(error);
      }

      // Handle 403 Forbidden — valid token but insufficient permissions
      if (error.response?.status === 403) {
        error.isAuthorizationError = true;

        console.warn(
          "Access forbidden - insufficient permissions for this resource",
        );
        return Promise.reject(error);
      }

      return Promise.reject(error);
    },
  );
}

// Initialize the API wrapper
export function initializeApiWrapper(): void {
  configureAxiosDefaults();
}
