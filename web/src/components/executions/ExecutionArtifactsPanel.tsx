import { useState, useMemo, useEffect, useCallback, useRef } from "react";
import { formatDistanceToNow } from "date-fns";
import {
  ChevronDown,
  ChevronRight,
  FileText,
  FileImage,
  File,
  BarChart3,
  Link as LinkIcon,
  Table2,
  Package,
  Loader2,
  Download,
  Eye,
  X,
  Radio,
} from "lucide-react";
import {
  useExecutionArtifacts,
  useArtifact,
  type ArtifactSummary,
  type ArtifactType,
} from "@/hooks/useArtifacts";
import { useArtifactStream } from "@/hooks/useArtifactStream";
import { useArtifactCursorPage } from "@/hooks/useArtifactCursorPage";
import LiveStreamControl from "@/components/common/LiveStreamControl";
import ArtifactCursorControls from "@/components/common/ArtifactCursorControls";
import { formatJsonValue } from "@/lib/format-utils";
import { OpenAPI } from "@/api/core/OpenAPI";
import {
  appendArtifactPreviewTail,
  ArtifactSseDecoder,
  ArtifactSseProtocolError,
} from "@/lib/artifact-live-preview";
import {
  artifactContentErrorMessage,
  artifactStreamErrorCode,
  artifactStreamErrorMessage,
  ARTIFACT_PREVIEW_BYTES,
  fetchArtifactPreview,
  LOG_FINALIZING_MESSAGE,
} from "@/lib/artifact-preview";
import { downloadArtifact } from "@/pages/artifacts/artifactHelpers";
import { Link } from "react-router-dom";

interface ExecutionArtifactsPanelProps {
  executionId: number;
  /** Whether the execution is still running (enables polling) */
  isRunning?: boolean;
  logsIncomplete?: boolean;
}

function getArtifactTypeIcon(type: ArtifactType) {
  switch (type) {
    case "file_text":
      return <FileText className="h-4 w-4 text-blue-500" />;
    case "file_image":
      return <FileImage className="h-4 w-4 text-purple-500" />;
    case "file_binary":
      return <File className="h-4 w-4 text-gray-500" />;
    case "file_datatable":
      return <Table2 className="h-4 w-4 text-green-500" />;
    case "progress":
      return <BarChart3 className="h-4 w-4 text-amber-500" />;
    case "url":
      return <LinkIcon className="h-4 w-4 text-cyan-500" />;
    case "other":
    default:
      return <Package className="h-4 w-4 text-gray-400" />;
  }
}

function getArtifactTypeBadge(type: ArtifactType): {
  label: string;
  classes: string;
} {
  switch (type) {
    case "file_text":
      return { label: "Text File", classes: "bg-blue-100 text-blue-800" };
    case "file_image":
      return { label: "Image", classes: "bg-purple-100 text-purple-800" };
    case "file_binary":
      return { label: "Binary", classes: "bg-gray-100 text-gray-800" };
    case "file_datatable":
      return { label: "Data Table", classes: "bg-green-100 text-green-800" };
    case "progress":
      return { label: "Progress", classes: "bg-amber-100 text-amber-800" };
    case "url":
      return { label: "URL", classes: "bg-cyan-100 text-cyan-800" };
    case "other":
    default:
      return { label: "Other", classes: "bg-gray-100 text-gray-700" };
  }
}

function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || bytes === 0) return "—";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

// ============================================================================
// Text File Artifact Detail
// ============================================================================

interface TextFileDetailProps {
  artifact: ArtifactSummary;
  executionId: number;
  isRunning?: boolean;
  onClose: () => void;
}

function TextFileDetail({
  artifact,
  executionId,
  isRunning = false,
  onClose,
}: TextFileDetailProps) {
  const artifactId = artifact.id;
  const versionNumber =
    artifact.selected_version?.execution === executionId
      ? artifact.selected_version.version
      : undefined;
  const versionId = artifact.selected_version?.id;
  const stream =
    artifact.classification === "runtime_log" &&
    artifact.scope === "action" &&
    artifact.owner !== "" &&
    artifact.ref.startsWith(`${artifact.owner}.`)
      ? // Both canonical forms are rooted in this exact action owner. The owner
        // ID only identifies the recorded naming form; the execution SSE route
        // independently resolves and authorizes the actual execution log.
        /^(?:owner_[1-9][0-9]*\.)?(stdout|stderr)\.log$/.exec(
          artifact.ref.slice(artifact.owner.length + 1),
        )?.[1]
      : undefined;
  // Execution completion does not end an already-open log subscription.
  const [followUntilLogSettles] = useState(isRunning && !!stream);
  const liveStream = followUntilLogSettles && !!stream;
  const [content, setContent] = useState<string | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [isLoadingContent, setIsLoadingContent] = useState(true);
  const [isStreaming, setIsStreaming] = useState(false);
  const [isWaiting, setIsWaiting] = useState(false);
  const [isFinalizing, setIsFinalizing] = useState(false);
  const [streamDone, setStreamDone] = useState(false);
  const [truncated, setTruncated] = useState(false);
  const preRef = useRef<HTMLPreElement>(null);
  const streamAbortRef = useRef<AbortController | null>(null);
  // Track whether the user has scrolled away from the bottom so we can
  // auto-scroll only when they're already at the end.
  const userScrolledAwayRef = useRef(false);

  // Auto-scroll the <pre> to the bottom when new content arrives,
  // unless the user has deliberately scrolled up.
  const scrollToBottom = useCallback(() => {
    const el = preRef.current;
    if (el && !userScrolledAwayRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, []);

  // Detect whether the user has scrolled away from the bottom.
  const handleScroll = useCallback(() => {
    const el = preRef.current;
    if (!el) return;
    const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
    userScrolledAwayRef.current = !atBottom;
  }, []);

  // ---- Streaming path (used when execution is running) ----
  /* eslint-disable react-hooks/set-state-in-effect -- subscribes to an external SSE stream and records its lifecycle */
  useEffect(() => {
    if (!liveStream) return;

    const token = localStorage.getItem("access_token");
    if (!token) {
      queueMicrotask(() => {
        setLoadError("Content unavailable or access denied");
        setIsLoadingContent(false);
      });
      return;
    }

    const controller = new AbortController();
    streamAbortRef.current = controller;
    setIsStreaming(true);
    setStreamDone(false);
    let offset: string | undefined;
    let preview = { text: "", truncated: false };
    let previewChanged = false;
    let denied = false;
    let scrollFrame: number | undefined;
    let publishFrame: number | undefined;
    const publishPreview = (force = false) => {
      if ((!previewChanged && !force) || denied) return;
      previewChanged = false;
      setContent(preview.text);
      setTruncated(preview.truncated);
      setLoadError(null);
      setIsLoadingContent(false);
      setIsWaiting(false);
      if (scrollFrame !== undefined) cancelAnimationFrame(scrollFrame);
      scrollFrame = requestAnimationFrame(() => {
        scrollFrame = undefined;
        scrollToBottom();
      });
    };
    const queuePreview = () => {
      if (publishFrame !== undefined || !previewChanged || denied) return;
      publishFrame = requestAnimationFrame(() => {
        publishFrame = undefined;
        if (!controller.signal.aborted) publishPreview();
      });
    };

    const handleStreamEvent = (eventName: string, data: string) => {
      switch (eventName) {
        case "waiting":
          setIsWaiting(true);
          setIsLoadingContent(false);
          if (data.includes("File found")) {
            setIsWaiting(false);
          }
          break;
        case "content":
          preview = appendArtifactPreviewTail(
            preview,
            data,
            offset === undefined,
          );
          previewChanged = true;
          break;
        case "append":
          preview = appendArtifactPreviewTail(preview, data);
          previewChanged = true;
          break;
        case "inline":
          preview = {
            text: "Stdout is stored in the execution result.",
            truncated: false,
          };
          finishStream();
          break;
        case "done":
          finishStream();
          break;
        case "attempt_replaced":
          resetPreview();
          break;
        case "error":
          if (
            offset !== undefined &&
            offset !== "0" &&
            artifactStreamErrorCode(data) === "inline_stdout_offset_beyond_end"
          ) {
            resetPreview();
            break;
          }
          denied = true;
          if (publishFrame !== undefined) cancelAnimationFrame(publishFrame);
          publishFrame = undefined;
          setLoadError(artifactStreamErrorMessage(data));
          setIsLoadingContent(false);
          setIsStreaming(false);
          controller.abort();
          break;
      }

      function resetPreview() {
        offset = undefined;
        preview = { text: "", truncated: false };
        previewChanged = false;
        if (publishFrame !== undefined) cancelAnimationFrame(publishFrame);
        publishFrame = undefined;
        setContent(null);
        setTruncated(false);
        setIsWaiting(true);
      }

      function finishStream() {
        if (publishFrame !== undefined) cancelAnimationFrame(publishFrame);
        publishFrame = undefined;
        publishPreview(true);
        setStreamDone(true);
        setIsStreaming(false);
        setIsWaiting(false);
        controller.abort();
      }
    };

    const consumeSseBlock = (block: string) => {
      let eventName = "message";
      let eventId: string | undefined;
      const dataLines: string[] = [];
      for (const line of block.split(/\r\n|\r|\n/)) {
        if (line.startsWith("event:")) {
          eventName = line.slice("event:".length).replace(/^ /, "");
        } else if (line.startsWith("data:")) {
          dataLines.push(line.slice("data:".length).replace(/^ /, ""));
        } else if (line.startsWith("id:")) {
          const value = line.slice(3).replace(/^ /, "");
          if (
            eventId !== undefined ||
            !/^(0|[1-9][0-9]{0,19})$/.test(value) ||
            BigInt(value) > 18446744073709551615n
          ) {
            throw new ArtifactSseProtocolError("Invalid execution log cursor");
          }
          eventId = value;
        }
      }
      if (
        (eventName !== "message" && dataLines.length === 0) ||
        (["content", "append"].includes(eventName) && eventId === undefined) ||
        (["inline", "attempt_replaced"].includes(eventName) &&
          eventId !== "0") ||
        (dataLines.length > 0 &&
          ![
            "content",
            "append",
            "done",
            "waiting",
            "error",
            "inline",
            "attempt_replaced",
          ].includes(eventName))
      ) {
        throw new ArtifactSseProtocolError("Invalid execution log event");
      }
      // Both transports send a strictly advancing raw-byte cursor for every
      // data event (legacy catch-up may send multiple `content` events). Empty
      // reads produce waiting/idle, not duplicate data. Check before displaying
      // any payload or overwriting the exact u64 resume string.
      if (eventId !== undefined) {
        const previous = BigInt(offset ?? "0");
        const next = BigInt(eventId);
        if (
          (["content", "append"].includes(eventName) && next <= previous) ||
          (eventName === "done" && next < previous)
        ) {
          throw new ArtifactSseProtocolError(
            "Execution log cursor did not advance",
          );
        }
      }
      // Protected done carries the final cursor (equality is expected). Legacy
      // done carries only data; neither form invents or changes a resume cursor.
      handleStreamEvent(eventName, dataLines.join("\n"));
      if (
        eventId !== undefined &&
        (eventName === "content" || eventName === "append")
      )
        offset = eventId;
    };

    void (async () => {
      let reconnectUntil: number | undefined;
      for (
        let attempt = 0;
        attempt < 128 && !controller.signal.aborted;
        attempt++
      ) {
        let retryable = true;
        try {
          const response = await fetch(
            `${OpenAPI.BASE}/api/v1/executions/${executionId}/logs/${stream}/stream${offset === undefined ? "" : `?offset=${offset}`}`,
            {
              headers: { Authorization: `Bearer ${token}` },
              signal: controller.signal,
            },
          );
          if (!response.ok || !response.body) {
            retryable = [500, 502, 503, 504].includes(response.status);
            await response.body?.cancel();
            throw new Error("Stream unavailable");
          }
          const reader = response.body.getReader();
          const cancelReader = () => {
            void reader.cancel().catch(() => {});
          };
          controller.signal.addEventListener("abort", cancelReader, {
            once: true,
          });
          try {
            const decoder = new ArtifactSseDecoder();
            while (!controller.signal.aborted) {
              const { value, done } = await reader.read();
              if (done || controller.signal.aborted) break;
              decoder.push(value, (block) => {
                consumeSseBlock(block);
                return !controller.signal.aborted;
              });
              // Keep only one pending publication of the latest bounded tail,
              // even when transport reads outrun React/browser painting.
              queuePreview();
            }
          } finally {
            controller.signal.removeEventListener("abort", cancelReader);
            try {
              await reader.cancel();
            } finally {
              reader.releaseLock();
            }
          }
        } catch (error) {
          if (error instanceof ArtifactSseProtocolError) {
            handleStreamEvent("error", "");
          }
          // Authorization/rate-limit failures and guarded SSE error events never
          // reconnect. Each new transport is independently authorized by the API.
        }
        if (controller.signal.aborted) return;
        reconnectUntil ??= Date.now() + 65_000;
        if (!retryable || Date.now() >= reconnectUntil) {
          handleStreamEvent("error", "");
          return;
        }
        await new Promise<void>((resolve) => {
          const finish = () => {
            clearTimeout(timer);
            controller.signal.removeEventListener("abort", finish);
            resolve();
          };
          const timer = setTimeout(finish, 1000);
          controller.signal.addEventListener("abort", finish, { once: true });
        });
      }
    })();

    return () => {
      controller.abort();
      if (publishFrame !== undefined) cancelAnimationFrame(publishFrame);
      if (scrollFrame !== undefined) cancelAnimationFrame(scrollFrame);
      streamAbortRef.current = null;
      setIsStreaming(false);
      setIsWaiting(false);
    };
  }, [executionId, stream, liveStream, scrollToBottom]);
  /* eslint-enable react-hooks/set-state-in-effect */

  // ---- Fetch fallback (used when not running, or SSE never connected) ----
  const fetchContent = useCallback(
    async (signal: AbortSignal) => {
      if (versionNumber === undefined) {
        setLoadError("Content unavailable or access denied");
        setIsLoadingContent(false);
        return;
      }
      const token = localStorage.getItem("access_token");
      const url = `${OpenAPI.BASE}/api/v1/artifacts/${artifactId}/versions/${versionNumber}/download?version_id=${versionId}`;
      try {
        const preview = await fetchArtifactPreview(
          url,
          {
            headers: {
              Authorization: `Bearer ${token}`,
              Range: `bytes=0-${ARTIFACT_PREVIEW_BYTES - 1}`,
            },
            signal,
          },
          {
            onFinalizing: () => {
              if (!signal.aborted) {
                setIsWaiting(true);
                setIsFinalizing(true);
                setIsLoadingContent(false);
              }
            },
          },
        );
        if (signal.aborted) return;
        setContent(preview.text);
        setTruncated(preview.truncated);
        setLoadError(null);
        setIsFinalizing(false);
      } catch (error) {
        if (!signal.aborted) setLoadError(artifactContentErrorMessage(error));
      } finally {
        if (!signal.aborted) {
          setIsLoadingContent(false);
          setIsWaiting(false);
        }
      }
    },
    [artifactId, versionNumber, versionId],
  );

  // When NOT running (execution completed), use download endpoint to get final content.
  // Finite previews wait for their exact version; an open stream keeps its
  // subscription through execution completion until delivery settles.
  useEffect(() => {
    if (liveStream) return;
    const controller = new AbortController();
    queueMicrotask(() => {
      if (!controller.signal.aborted) void fetchContent(controller.signal);
    });
    return () => controller.abort();
  }, [liveStream, fetchContent]);

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50"
      onClick={onClose}
    >
      <div
        className="bg-white rounded-lg shadow-xl w-full max-w-3xl max-h-[80vh] flex flex-col m-4"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between px-5 py-3 border-b border-gray-200">
          <h3 className="text-base font-semibold text-gray-900 flex items-center gap-2">
            <FileText className="h-4 w-4 text-blue-500" />
            {artifact.name ?? "Text File"} — Execution #{executionId},{" "}
            {liveStream
              ? `live ${stream}`
              : `v${versionNumber ?? "unavailable"}`}
          </h3>
          <div className="flex items-center gap-2">
            {isStreaming && !streamDone && (
              <div className="flex items-center gap-1 text-xs text-green-600">
                <Radio className="h-3 w-3 animate-pulse" />
                <span>Streaming</span>
              </div>
            )}
            {streamDone && (
              <span className="text-xs text-gray-500">Stream complete</span>
            )}
            {isWaiting && (
              <div className="flex items-center gap-1 text-xs text-amber-600">
                <Loader2 className="h-3 w-3 animate-spin" />
                <span>
                  {isFinalizing ? LOG_FINALIZING_MESSAGE : "Waiting for file…"}
                </span>
              </div>
            )}
            <button
              onClick={onClose}
              aria-label="Close preview"
              className="text-gray-400 hover:text-gray-600 p-1 rounded"
            >
              <X className="h-4 w-4" />
            </button>
          </div>
        </div>

        <div className="flex-1 overflow-hidden p-4">
          {truncated && (
            <p className="text-xs text-gray-500">
              {liveStream
                ? "Live preview limited to the most recent 64 KiB; older output was omitted."
                : "Preview limited to the first 64 KiB."}{" "}
              Download the file to read the full content.
            </p>
          )}
          {isLoadingContent && !isWaiting && (
            <div className="flex items-center gap-2 py-2 text-sm text-gray-500">
              <Loader2 className="h-4 w-4 animate-spin" />
              Loading content…
            </div>
          )}

          {loadError && (
            <p className="text-xs text-red-600 italic">Error: {loadError}</p>
          )}

          {!isLoadingContent && !loadError && content !== null && (
            <pre
              ref={preRef}
              onScroll={handleScroll}
              className="h-full max-h-[60vh] overflow-y-auto bg-gray-900 text-gray-100 rounded p-3 text-xs font-mono whitespace-pre-wrap break-all"
            >
              {content || <span className="text-gray-500 italic">(empty)</span>}
            </pre>
          )}

          {isWaiting && content === null && !loadError && (
            <div className="bg-gray-900 rounded p-3 text-xs text-gray-500 italic">
              Waiting for the worker to write the file…
            </div>
          )}
        </div>
      </div>
    </div>
  );
}

// ============================================================================
// Progress Artifact Detail
// ============================================================================

interface ProgressDetailProps {
  artifactId: number;
  isRunning?: boolean;
  onClose: () => void;
}

function ProgressDetail({
  artifactId,
  isRunning = false,
  onClose,
}: ProgressDetailProps) {
  const { data: artifactData, isLoading } = useArtifact(artifactId, isRunning);
  const artifact = artifactData?.data;

  const progressEntries = useMemo(() => {
    if (!artifact?.data || !Array.isArray(artifact.data)) return [];
    return artifact.data as Array<Record<string, unknown>>;
  }, [artifact]);

  const latestEntry =
    progressEntries.length > 0
      ? progressEntries[progressEntries.length - 1]
      : null;
  const latestPercent =
    latestEntry && typeof latestEntry.percent === "number"
      ? latestEntry.percent
      : null;

  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/50"
      onClick={onClose}
    >
      <div
        className="bg-white rounded-lg shadow-xl w-full max-w-2xl max-h-[80vh] flex flex-col m-4"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between px-5 py-3 border-b border-gray-200">
          <h3 className="text-base font-semibold text-gray-900 flex items-center gap-2">
            <BarChart3 className="h-4 w-4 text-amber-500" />
            {artifact?.name ?? "Progress"}
          </h3>
          <button
            onClick={onClose}
            className="text-gray-400 hover:text-gray-600 p-1 rounded"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="p-5 overflow-y-auto">
          {isLoading && (
            <div className="flex items-center gap-2 py-2 text-sm text-gray-500">
              <Loader2 className="h-4 w-4 animate-spin" />
              Loading progress…
            </div>
          )}

          {!isLoading && latestPercent != null && (
            <div className="mb-4">
              <div className="flex items-center justify-between text-xs text-gray-600 mb-1">
                <span>
                  {latestEntry?.message
                    ? formatJsonValue(latestEntry.message)
                    : `${latestPercent}%`}
                </span>
                <span className="font-mono">{latestPercent}%</span>
              </div>
              <div className="w-full bg-gray-200 rounded-full h-2.5">
                <div
                  className="bg-amber-500 h-2.5 rounded-full transition-all duration-300"
                  style={{ width: `${Math.min(latestPercent, 100)}%` }}
                />
              </div>
            </div>
          )}

          {!isLoading && progressEntries.length > 0 && (
            <div className="max-h-64 overflow-y-auto">
              <table className="w-full text-xs">
                <thead>
                  <tr className="text-left text-gray-500 border-b border-gray-200">
                    <th className="pb-1 pr-2">#</th>
                    <th className="pb-1 pr-2">%</th>
                    <th className="pb-1 pr-2">Message</th>
                    <th className="pb-1">Time</th>
                  </tr>
                </thead>
                <tbody>
                  {progressEntries.map((entry, idx) => (
                    <tr
                      key={idx}
                      className="border-b border-gray-100 last:border-0"
                    >
                      <td className="py-1 pr-2 text-gray-400 font-mono">
                        {typeof entry.iteration === "number"
                          ? entry.iteration
                          : idx + 1}
                      </td>
                      <td className="py-1 pr-2 font-mono">
                        {typeof entry.percent === "number"
                          ? `${entry.percent}%`
                          : "—"}
                      </td>
                      <td className="py-1 pr-2 text-gray-700 truncate max-w-[200px]">
                        {entry.message ? formatJsonValue(entry.message) : "—"}
                      </td>
                      <td className="py-1 text-gray-400 whitespace-nowrap">
                        {entry.timestamp
                          ? formatDistanceToNow(
                              new Date(String(entry.timestamp)),
                              { addSuffix: true },
                            )
                          : "—"}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}

          {!isLoading && progressEntries.length === 0 && (
            <p className="text-xs text-gray-500 italic">
              No progress entries yet.
            </p>
          )}
        </div>
      </div>
    </div>
  );
}

// ============================================================================
// Main Panel
// ============================================================================

export default function ExecutionArtifactsPanel(
  props: ExecutionArtifactsPanelProps,
) {
  return <ExecutionArtifactsView key={props.executionId} {...props} />;
}

function ExecutionArtifactsView({
  executionId,
  isRunning = false,
  logsIncomplete = false,
}: ExecutionArtifactsPanelProps) {
  const pageSize = 20;
  const [paused, setPaused] = useState(false);
  const browse = useArtifactCursorPage("execution", paused, executionId);
  const [downloadError, setDownloadError] = useState<string | null>(null);
  const [expandedId, setExpandedId] = useState<number | null>(null);
  const [previewProgressId, setPreviewProgressId] = useState<number | null>(
    null,
  );
  const [previewTextFile, setPreviewTextFile] =
    useState<ArtifactSummary | null>(null);

  // Subscribe to real-time artifact notifications for this execution.
  // WebSocket-driven cache invalidation replaces most of the polling need,
  // but we keep polling as a fallback (staleTime/refetchInterval in the hook).
  const { isConnected } = useArtifactStream({ executionId, paused });

  const { data, isLoading, error } = useExecutionArtifacts(
    executionId,
    isRunning,
    { cursor: browse.cursor, perPage: pageSize },
    paused,
  );

  const artifacts: ArtifactSummary[] = useMemo(() => {
    return data?.items ?? [];
  }, [data]);

  // Don't render anything if there are no artifacts and we're not loading
  if (
    !isLoading &&
    artifacts.length === 0 &&
    !browse.hasPrevious &&
    !data?.has_more &&
    !error
  ) {
    return null;
  }

  return (
    <div className="bg-white shadow rounded-lg">
      {/* Header */}
      <div className="flex items-center justify-between p-4">
        <div className="flex items-center gap-2">
          <Package className="h-4 w-4 text-indigo-500" />
          <h2 className="text-lg font-semibold">Artifacts</h2>
          {!isLoading && (
            <span className="text-xs text-gray-500">
              ({artifacts.length} shown)
            </span>
          )}
          {isRunning && (
            <div className="flex items-center gap-1.5 text-xs text-blue-600">
              <Loader2 className="h-3 w-3 animate-spin" />
              <span>Live</span>
            </div>
          )}
        </div>
        <LiveStreamControl
          paused={paused}
          onTogglePaused={() => setPaused((value) => !value)}
          connected={isConnected}
          maxItems={pageSize}
          itemLabel="artifacts"
          showRetentionHint={false}
        />
      </div>

      {/* Content */}
      <div className="px-4 pb-4">
        {logsIncomplete && (
          <p
            role="status"
            className="mb-3 rounded bg-amber-50 p-3 text-sm text-amber-900"
          >
            Log delivery is incomplete for this execution.
          </p>
        )}
        {downloadError && (
          <p className="text-sm text-red-600">{downloadError}</p>
        )}
        {isLoading && (
          <div className="flex items-center justify-center py-8">
            <Loader2 className="h-5 w-5 animate-spin text-gray-400" />
            <span className="ml-2 text-sm text-gray-500">
              Loading artifacts…
            </span>
          </div>
        )}

        {error && (
          <div className="bg-red-50 border border-red-200 text-red-700 px-4 py-3 rounded text-sm">
            Error loading artifacts:{" "}
            {error instanceof Error ? error.message : "Unknown error"}
          </div>
        )}

        {!isLoading && !error && artifacts.length > 0 && (
          <div className="divide-y divide-gray-100">
            {artifacts.map((artifact) => {
              const badge = getArtifactTypeBadge(artifact.type);
              const isProgress = artifact.type === "progress";
              const isTextFile = artifact.type === "file_text";
              const isFile = [
                "file_text",
                "file_binary",
                "file_image",
                "file_datatable",
              ].includes(artifact.type);
              const isExpanded = expandedId === artifact.id;

              return (
                <div key={artifact.id}>
                  {/* Compact row: icon + name + type badge */}
                  <button
                    className="w-full flex items-center gap-2 px-3 py-2 text-left hover:bg-gray-50 transition-colors rounded"
                    onClick={() =>
                      setExpandedId(isExpanded ? null : artifact.id)
                    }
                  >
                    {isExpanded ? (
                      <ChevronDown className="h-3.5 w-3.5 text-gray-400 flex-shrink-0" />
                    ) : (
                      <ChevronRight className="h-3.5 w-3.5 text-gray-400 flex-shrink-0" />
                    )}
                    {getArtifactTypeIcon(artifact.type)}
                    <span
                      className="text-sm text-gray-900 truncate flex-1 min-w-0"
                      title={artifact.name ?? artifact.ref}
                    >
                      {artifact.name ?? artifact.ref}
                    </span>
                    <span
                      className={`inline-flex px-1.5 py-0.5 rounded text-[10px] font-medium flex-shrink-0 ${badge.classes}`}
                    >
                      {badge.label}
                    </span>
                  </button>

                  {/* Expanded detail dropdown */}
                  {isExpanded && (
                    <div className="px-3 pb-3 ml-9 space-y-2">
                      <dl className="grid grid-cols-2 gap-x-4 gap-y-1 text-xs">
                        <dt className="text-gray-500">Ref</dt>
                        <dd
                          className="font-mono text-gray-700 truncate"
                          title={artifact.ref}
                        >
                          {artifact.ref}
                        </dd>
                        {artifact.selected_version?.size_bytes != null &&
                          artifact.selected_version.size_bytes > 0 && (
                            <>
                              <dt className="text-gray-500">Size</dt>
                              <dd className="text-gray-700">
                                {formatBytes(
                                  artifact.selected_version.size_bytes,
                                )}
                              </dd>
                            </>
                          )}
                        <dt className="text-gray-500">Created</dt>
                        <dd className="text-gray-700">
                          {formatDistanceToNow(new Date(artifact.created), {
                            addSuffix: true,
                          })}
                        </dd>
                      </dl>
                      <p className="text-xs text-gray-500">
                        Execution #{executionId}, v
                        {artifact.selected_version?.version ?? "unavailable"}
                      </p>
                      <div className="flex items-center gap-1 pt-1">
                        {artifact.selected_version?.execution ===
                          executionId && (
                          <Link
                            className="text-xs text-blue-600"
                            to={`/artifacts/${artifact.id}?execution=${executionId}&version=${artifact.selected_version.version}&version_id=${artifact.selected_version.id}`}
                          >
                            View details
                          </Link>
                        )}
                        {(isProgress || isTextFile) && (
                          <button
                            onClick={() => {
                              if (isProgress) setPreviewProgressId(artifact.id);
                              else setPreviewTextFile(artifact);
                            }}
                            className="inline-flex items-center gap-1 px-2 py-1 text-xs rounded hover:bg-gray-100 text-gray-600 hover:text-blue-600"
                          >
                            <Eye className="h-3.5 w-3.5" />
                            Preview
                          </button>
                        )}
                        {isFile && (
                          <button
                            disabled={
                              artifact.selected_version?.execution !==
                              executionId
                            }
                            onClick={() => {
                              if (
                                artifact.selected_version?.execution !==
                                executionId
                              )
                                return;
                              setDownloadError(null);
                              void downloadArtifact(
                                artifact.id,
                                artifact.ref,
                                artifact.selected_version.version,
                                artifact.selected_version.id,
                              ).catch((error: unknown) =>
                                setDownloadError(
                                  artifactContentErrorMessage(error),
                                ),
                              );
                            }}
                            className="inline-flex items-center gap-1 px-2 py-1 text-xs rounded hover:bg-gray-100 text-gray-600 hover:text-blue-600"
                          >
                            <Download className="h-3.5 w-3.5" />
                            Download
                          </button>
                        )}
                      </div>
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}

        {data && !error && (
          <ArtifactCursorControls
            hasPrevious={browse.hasPrevious}
            hasMore={data.has_more && !!data.next_cursor}
            onPrevious={browse.previous}
            onNext={() => {
              if (data.next_cursor) browse.next(data.next_cursor);
            }}
            disabled={isLoading}
          />
        )}
        <p className="mt-3 text-xs text-gray-500">
          Live refreshes and resuming updates return to page one.
        </p>

        {/* Preview modals */}
        {previewProgressId != null && (
          <ProgressDetail
            artifactId={previewProgressId}
            isRunning={isRunning}
            onClose={() => setPreviewProgressId(null)}
          />
        )}
        {previewTextFile != null && (
          <TextFileDetail
            key={`${previewTextFile.id}:${previewTextFile.selected_version?.id}`}
            artifact={previewTextFile}
            executionId={executionId}
            isRunning={isRunning}
            onClose={() => setPreviewTextFile(null)}
          />
        )}
      </div>
    </div>
  );
}
