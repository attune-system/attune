import axios from "axios";

const refreshClient = axios.create({ timeout: 10000 });
const rotationRecordKey = "attune:refresh-rotation";
let inFlight:
  { credential: string | null; promise: Promise<string> } | undefined;

export function readBrowserSession() {
  return {
    access: localStorage.getItem("access_token"),
    refresh: localStorage.getItem("refresh_token"),
    rotation: localStorage.getItem(rotationRecordKey),
  };
}

export type BrowserSession = ReturnType<typeof readBrowserSession>;

export function isCurrentBrowserSession(session: BrowserSession): boolean {
  return (
    localStorage.getItem("refresh_token") === session.refresh &&
    localStorage.getItem("access_token") === session.access
  );
}

async function credentialFingerprint(credential: string): Promise<string> {
  const digest = await crypto.subtle.digest(
    "SHA-256",
    new TextEncoder().encode(credential),
  );
  return Array.from(new Uint8Array(digest), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
}

function rotationFamily(fingerprint: string, record: string | null): string {
  const [attempted, successor, family] = (record ?? "").split(":");
  return successor === fingerprint || attempted === fingerprint
    ? family || attempted
    : fingerprint;
}

export async function isSameBrowserSession(
  before: BrowserSession,
  after: BrowserSession,
): Promise<boolean> {
  if (!before.refresh || !after.refresh || !after.access) return false;
  if (before.refresh === after.refresh) return before.access === after.access;
  if (!crypto.subtle) return false;
  const [oldFingerprint, newFingerprint, accessFingerprint] = await Promise.all(
    [
      credentialFingerprint(before.refresh),
      credentialFingerprint(after.refresh),
      credentialFingerprint(after.access),
    ],
  );
  const [attempted, successor, , recordedAccess] = (after.rotation ?? "").split(
    ":",
  );
  return (
    (successor || attempted) === newFingerprint &&
    recordedAccess === accessFingerprint &&
    rotationFamily(oldFingerprint, before.rotation) ===
      rotationFamily(newFingerprint, after.rotation)
  );
}

/** Callers sharing a credential share one rotation. Web Locks also serialize tabs. */
export function refreshSession(): Promise<string> {
  const session = readBrowserSession();
  const observed = session.refresh;
  if (inFlight?.credential === observed) return inFlight.promise;
  const rotate = async () => {
    if (!observed) throw new Error("No refresh session");
    const [fingerprint, accessFingerprint] = await Promise.all([
      credentialFingerprint(observed),
      session.access ? credentialFingerprint(session.access) : "",
    ]);
    const record = localStorage.getItem(rotationRecordKey);
    const [attempted] = (record ?? "").split(":");
    if (!isCurrentBrowserSession(session)) {
      // Another tab may have completed a rotation under the lock.
      const current = readBrowserSession();
      if (
        current.access &&
        (await isSameBrowserSession(session, current)) &&
        isCurrentBrowserSession(current)
      ) {
        return current.access;
      }
      throw new Error("Session changed during refresh");
    }
    if (attempted === fingerprint)
      throw new Error("Refresh outcome unavailable. Sign in again.");

    // Record the attempt before sending it. An interrupted request may have
    // consumed the credential, even if no tab received the successor.
    const family = rotationFamily(fingerprint, record);
    localStorage.setItem(
      rotationRecordKey,
      `${fingerprint}::${family}:${accessFingerprint}`,
    );
    const base = import.meta.env.VITE_API_BASE_URL || "";
    const response = await refreshClient.post(`${base}/auth/refresh`, {
      refresh_token: observed,
    });
    const tokens = response.data.data;
    const [successorFingerprint, successorAccess] = await Promise.all([
      credentialFingerprint(tokens.refresh_token),
      credentialFingerprint(tokens.access_token),
    ]);
    if (!isCurrentBrowserSession(session))
      throw new Error("Session changed during refresh");
    localStorage.setItem(
      rotationRecordKey,
      `${fingerprint}:${successorFingerprint}:${family}:${successorAccess}`,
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

/** Apply the sign-in policy only to the session that failed. */
export async function refreshSessionForApi(): Promise<string> {
  const session = readBrowserSession();
  try {
    return await refreshSession();
  } catch (error) {
    requireSignInForSession(session);
    throw error;
  }
}

export function requireSignInForSession(session: BrowserSession): void {
  if (!isCurrentBrowserSession(session)) return;
  localStorage.removeItem("access_token");
  localStorage.removeItem("refresh_token");

  const currentPath = window.location.pathname;
  if (currentPath !== "/login") {
    sessionStorage.setItem("redirect_after_login", currentPath);
  }
  finishBrowserLogout();
}

export function finishBrowserLogout(): void {
  // Insecure origins cannot use Secure auth cookies or send Fetch Metadata.
  if (!window.isSecureContext) {
    window.location.href = "/login";
    return;
  }

  // Navigate through the provider logout redirect without reading it in script.
  const form = document.createElement("form");
  form.method = "POST";
  form.action = "/auth/logout";
  document.body.append(form);
  form.submit();
  form.remove();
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
