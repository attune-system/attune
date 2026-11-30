import { refreshSessionForApi } from "./session-refresh";
import axios, {
  type AxiosError,
  type AxiosInstance,
  type InternalAxiosRequestConfig,
} from "axios";

const API_BASE_URL = import.meta.env.VITE_API_BASE_URL || "";

// Create axios instance
export const apiClient: AxiosInstance = axios.create({
  baseURL: API_BASE_URL,
  timeout: 30000,
  headers: {
    "Content-Type": "application/json",
  },
});

// Request interceptor - add JWT token
apiClient.interceptors.request.use(
  (config: InternalAxiosRequestConfig) => {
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

// Response interceptor - handle token refresh and authentication errors
apiClient.interceptors.response.use(
  (response) => response,
  async (error: AxiosError) => {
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

      const accessToken = await refreshSessionForApi();
      if (accessToken !== localStorage.getItem("access_token")) {
        return Promise.reject(error);
      }

      originalRequest.headers.Authorization = `Bearer ${accessToken}`;
      return apiClient(originalRequest);
    }

    // Handle 403 Forbidden - valid token but insufficient permissions
    if (error.response?.status === 403) {
      const enhancedError = error as AxiosError & {
        isAuthorizationError?: boolean;
      };
      enhancedError.isAuthorizationError = true;

      console.warn(
        "Access forbidden - insufficient permissions for this resource",
      );
      return Promise.reject(enhancedError);
    }

    return Promise.reject(error);
  },
);
