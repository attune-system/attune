/* eslint-disable react-refresh/only-export-components -- exporting useAuth hook alongside AuthProvider is standard React pattern */
import {
  createContext,
  useContext,
  useState,
  useEffect,
  useRef,
  ReactNode,
} from "react";
import { AuthService } from "@/api";
import type { CurrentUserResponse } from "@/api";
import {
  startTokenRefreshMonitor,
  stopTokenRefreshMonitor,
} from "@/lib/api-wrapper";
import { safeErrorSummary } from "@/lib/safe-error-summary";

import {
  isCurrentBrowserSession,
  readBrowserSession,
  revokeBrowserSession,
} from "@/lib/session-refresh";

interface AuthContextType {
  user: CurrentUserResponse | null;
  isAuthenticated: boolean;
  isLoading: boolean;
  login: (redirectTo?: string) => void;
  logout: () => Promise<void>;
  refreshUser: () => Promise<void>;
  getToken: () => string | null;
  completeLogin: (params: {
    accessToken: string;
    refreshToken: string;
  }) => Promise<void>;
}

const AuthContext = createContext<AuthContextType | undefined>(undefined);

interface AuthProviderProps {
  children: ReactNode;
}

export function AuthProvider({ children }: AuthProviderProps) {
  const [user, setUser] = useState<CurrentUserResponse | null>(null);
  const [isLoading, setIsLoading] = useState(true);

  const userLoad = useRef(0);

  async function loadUser() {
    const load = ++userLoad.current;
    try {
      while (load === userLoad.current) {
        const session = readBrowserSession();
        if (!session.access) {
          setUser(null);
          return;
        }

        try {
          const response = await AuthService.getCurrentUser();
          if (load !== userLoad.current) return;
          if (!isCurrentBrowserSession(session)) continue;
          setUser(response.data);
        } catch (error) {
          if (load !== userLoad.current) return;
          if (!isCurrentBrowserSession(session)) continue;
          console.error("Failed to load user:", safeErrorSummary(error));
          localStorage.removeItem("access_token");
          localStorage.removeItem("refresh_token");
          setUser(null);
        }
        return;
      }
    } finally {
      if (load === userLoad.current) setIsLoading(false);
    }
  }

  useEffect(() => {
    void loadUser();
  }, []);

  // Start/stop token refresh monitoring based on auth state
  useEffect(() => {
    if (user) {
      startTokenRefreshMonitor();
    } else {
      stopTokenRefreshMonitor();
    }

    return () => {
      stopTokenRefreshMonitor();
    };
  }, [user]);

  const login = (redirectTo?: string) => {
    const redirectParam = redirectTo
      ? `?redirect_to=${encodeURIComponent(redirectTo)}`
      : "";
    window.location.href = `/auth/oidc/login${redirectParam}`;
  };

  const logout = async () => {
    await revokeBrowserSession();
    localStorage.removeItem("access_token");
    localStorage.removeItem("refresh_token");
    stopTokenRefreshMonitor();
    setUser(null);
    // Keep the provider redirect in browser navigation, including any ID token hint.
    const form = document.createElement("form");
    form.method = "POST";
    form.action = "/auth/logout";
    document.body.append(form);
    form.submit();
    form.remove();
  };

  const refreshUser = async () => {
    await loadUser();
  };

  const getToken = () => {
    return localStorage.getItem("access_token");
  };

  const completeLogin = async ({
    accessToken,
    refreshToken,
  }: {
    accessToken: string;
    refreshToken: string;
  }) => {
    localStorage.setItem("access_token", accessToken);
    localStorage.setItem("refresh_token", refreshToken);
    try {
      window.dispatchEvent(new CustomEvent("auth:token-changed"));
    } catch {
      // Older browsers — best-effort.
    }
    await loadUser();
  };

  const value: AuthContextType = {
    user,
    isAuthenticated: !!user,
    isLoading,
    login,
    logout,
    refreshUser,
    getToken,
    completeLogin,
  };

  return <AuthContext.Provider value={value}>{children}</AuthContext.Provider>;
}

export function useAuth() {
  const context = useContext(AuthContext);
  if (context === undefined) {
    throw new Error("useAuth must be used within an AuthProvider");
  }
  return context;
}
