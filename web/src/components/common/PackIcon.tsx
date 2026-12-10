import { useState } from "react";
import { Cog } from "lucide-react";
import { packIconUrl } from "@/utils/packIcons";

type PackIconProps = {
  packRef?: string | null;
  size?: "xs" | "sm" | "md" | "lg";
  className?: string;
  title?: string;
};

const SIZE_CLASSES = {
  xs: "h-4 w-4",
  sm: "h-5 w-5",
  md: "h-8 w-8",
  lg: "h-10 w-10",
};

const FALLBACK_ICON_CLASSES = {
  xs: "h-3 w-3",
  sm: "h-3.5 w-3.5",
  md: "h-5 w-5",
  lg: "h-6 w-6",
};

const missingIconUrls = new Set<string>();
const pendingIconChecks = new Set<string>();
const ICON_RETRY_DELAY_MS = 5 * 60 * 1000;

async function checkMissingIcon(src: string) {
  if (missingIconUrls.has(src) || pendingIconChecks.has(src)) return;
  pendingIconChecks.add(src);
  try {
    // Image error events omit the HTTP status. Check it once for all rows.
    const response = await fetch(src, { method: "HEAD" });
    if (response.status === 404) {
      missingIconUrls.add(src);
      window.setTimeout(() => missingIconUrls.delete(src), ICON_RETRY_DELAY_MS);
    }
  } catch {
    // A network failure leaves the URL eligible for the next load.
  } finally {
    pendingIconChecks.delete(src);
  }
}

export default function PackIcon({
  packRef,
  size = "sm",
  className = "",
  title,
}: PackIconProps) {
  const normalizedPackRef = packRef?.trim();
  // Navigate to the HTTP response even when opened as a document: blob URLs
  // discard the API's sandbox CSP and inherit the UI's origin and policy.
  const src = normalizedPackRef ? packIconUrl(normalizedPackRef) : null;
  const wrapperClass = `${SIZE_CLASSES[size]} ${className} inline-flex flex-shrink-0 items-center justify-center overflow-hidden rounded bg-gray-100 text-gray-500`;

  return (
    <span className={wrapperClass} title={title || packRef || "Pack icon"}>
      <PackIconImage key={src} src={src} size={size} />
    </span>
  );
}

function PackIconImage({
  src,
  size,
}: {
  src: string | null;
  size: keyof typeof FALLBACK_ICON_CLASSES;
}) {
  const [failed, setFailed] = useState(false);
  if (!src || failed || missingIconUrls.has(src)) {
    return <Cog className={FALLBACK_ICON_CLASSES[size]} />;
  }

  return (
    <img
      src={src}
      alt=""
      className="h-full w-full object-contain"
      onError={() => {
        setFailed(true);
        void checkMissingIcon(src);
      }}
    />
  );
}
