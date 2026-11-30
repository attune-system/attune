import axios from "axios";

const refreshClient = axios.create({ timeout: 10000 });
const rotationRecordKey = "attune:refresh-rotation";
let inFlight:
  { credential: string | null; promise: Promise<string> } | undefined;

async function credentialFingerprint(credential: string): Promise<string> {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(credential),
  );
  return Array.from(new Uint8Array(digest), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
}

/** Callers sharing a credential share one rotation. Web Locks also serialize tabs. */
export function refreshSession(): Promise<string> {
  const observed = localStorage.getItem("refresh_token");
  if (inFlight?.credential === observed) return inFlight.promise;
  const rotate = async () => {
    if (!observed) throw new Error("No refresh session");
    const fingerprint = await credentialFingerprint(observed);
    const [attempted, successor] = (
      localStorage.getItem(rotationRecordKey) ?? ""
    ).split(":");
    const current = localStorage.getItem("refresh_token");
    if (current !== observed) {
      // Another tab may have completed this exact rotation under the lock.
      if (
        current &&
        attempted === fingerprint &&
        successor === (await credentialFingerprint(current)) &&
        localStorage.getItem("refresh_token") === current
      ) {
        const access = localStorage.getItem("access_token");
        if (access) return access;
      }
      throw new Error("Session changed during refresh");
    }
    if (attempted === fingerprint)
      throw new Error("Refresh outcome unavailable. Sign in again.");

    // Record the attempt before sending it. An interrupted request may have
    // consumed the credential, even if no tab received the successor.
    localStorage.setItem(rotationRecordKey, fingerprint);
    const base = import.meta.env.VITE_API_BASE_URL || "";
    const response = await refreshClient.post(`${base}/auth/refresh`, {
      refresh_token: observed,
    });
    const tokens = response.data.data;
    const successorFingerprint = await credentialFingerprint(
      tokens.refresh_token,
    );
    if (localStorage.getItem("refresh_token") !== observed)
      throw new Error("Session changed during refresh");
    localStorage.setItem(
      rotationRecordKey,
      `${fingerprint}:${successorFingerprint}`,
    );
    localStorage.setItem("access_token", tokens.access_token);
    localStorage.setItem("refresh_token", tokens.refresh_token);
    window.dispatchEvent(new CustomEvent("auth:token-changed"));
    return tokens.access_token as string;
  };
  const run = async (): Promise<string> => {
    if (navigator.locks)
      return await navigator.locks.request(
        "attune-interactive-refresh",
        rotate,
      );
    throw new Error(
      "Session refresh requires Web Locks. Use a supported browser over HTTPS and sign in again.",
    );
  };
  const promise = run().finally(() => {
    if (inFlight?.promise === promise) inFlight = undefined;
  });
  inFlight = { credential: observed, promise };
  return promise;
}

/** Apply the API client's sign-in policy only to the session that failed. */
export async function refreshSessionForApi(): Promise<string> {
  const refresh = localStorage.getItem("refresh_token");
  const access = localStorage.getItem("access_token");
  try {
    return await refreshSession();
  } catch (error) {
    if (
      localStorage.getItem("refresh_token") === refresh &&
      localStorage.getItem("access_token") === access
    ) {
      clearSessionAndRedirect();
    }
    throw error;
  }
}

function clearSessionAndRedirect(): void {
  localStorage.removeItem("access_token");
  localStorage.removeItem("refresh_token");

  const currentPath = window.location.pathname;
  if (currentPath !== "/login" && currentPath !== "/auth/logout") {
    sessionStorage.setItem("redirect_after_login", currentPath);
  }

  if (currentPath !== "/auth/logout") {
    window.location.href = "/auth/logout";
  }
}

/** Fail without clearing local state when server revocation cannot be confirmed. */
export async function revokeBrowserSession(): Promise<void> {
  const refresh = localStorage.getItem("refresh_token");
  if (!refresh) return;
  const base = import.meta.env.VITE_API_BASE_URL || "";
  try {
    await refreshClient.post(`${base}/auth/session/logout`, {
      refresh_token: refresh,
    });
  } catch {
    throw new Error(
      "Session revocation failed. Check your connection and retry signing out.",
    );
  }
}
