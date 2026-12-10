import { act, renderHook } from "@testing-library/react";
import {
  QueryClient,
  QueryClientProvider,
  QueryObserver,
} from "@tanstack/react-query";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type {
  Notification,
  NotificationHandler,
} from "@/contexts/WebSocketContext";
import { useExecutionStream } from "./useExecutionStream";

let connected = true;
let notificationHandler: NotificationHandler | undefined;

vi.mock("@/contexts/WebSocketContext", () => ({
  useEntityNotifications: (
    _entityType: string,
    handler: NotificationHandler,
  ) => {
    notificationHandler = handler;
    return { connected };
  },
}));

beforeEach(() => {
  connected = true;
  notificationHandler = undefined;
});

describe("useExecutionStream", () => {
  it("refreshes execution details and artifacts when an execution becomes terminal", () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

    renderHook(() => useExecutionStream({ executionId: 42 }), {
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={queryClient}>
          {children}
        </QueryClientProvider>
      ),
    });

    const notification: Notification = {
      notification_type: "execution_status_changed",
      entity_type: "execution",
      entity_id: 42,
      payload: { status: "completed", old_status: "running" },
      timestamp: "2026-09-16T17:30:37Z",
    };

    act(() => notificationHandler?.(notification));

    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["executions", 42],
      exact: true,
    });
    expect(invalidateQueries).toHaveBeenCalledWith({
      queryKey: ["artifacts", "execution", 42],
      exact: true,
    });
  });

  it("uses the streamed list fields without refetching active execution lists", () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: Infinity } },
    });
    const unfilteredKey = ["executions", { page: 1 }];
    const matchingKey = [
      "executions",
      {
        traceTag: "event.core.timer.42",
        executor: 17,
        packName: "core",
        enforcement: 7,
      },
    ];
    const differentTagKey = ["executions", { traceTag: "different.tag" }];
    const differentExecutorKey = ["executions", { executor: 18 }];
    const differentPackKey = ["executions", { packName: "other" }];
    const differentEnforcementKey = ["executions", { enforcement: 8 }];
    const fetchList = vi.fn(async () => ({ items: [] }));
    const subscriptions = [
      unfilteredKey,
      matchingKey,
      differentTagKey,
      differentExecutorKey,
      differentPackKey,
      differentEnforcementKey,
    ].map((queryKey) =>
      new QueryObserver(queryClient, {
        queryKey,
        initialData: { items: [] },
        queryFn: fetchList,
      }).subscribe(() => {}),
    );
    const hook = renderHook(() => useExecutionStream(), {
      wrapper: ({ children }: { children: ReactNode }) => (
        <QueryClientProvider client={queryClient}>
          {children}
        </QueryClientProvider>
      ),
    });

    const created = "2026-09-16T17:30:37Z";
    const row = {
      id: 42,
      action_ref: "core.echo",
      rule_ref: "core.echo_on_timer",
      trigger_ref: "core.timer",
      trace_tag: "event.core.timer.42",
      executor: 17,
      enforcement: 7,
      status: "requested",
      created,
      updated: created,
    };
    try {
      act(() =>
        notificationHandler?.({
          notification_type: "execution_created",
          entity_type: "execution",
          entity_id: row.id,
          payload: { ...row, auth_mode: "full" },
          timestamp: created,
        }),
      );

      expect(queryClient.getQueryData(unfilteredKey)).toMatchObject({
        items: [row],
      });
      expect(queryClient.getQueryData(matchingKey)).toMatchObject({
        items: [row],
      });
      expect(queryClient.getQueryData(differentTagKey)).toEqual({ items: [] });
      expect(queryClient.getQueryData(differentExecutorKey)).toEqual({
        items: [],
      });
      expect(queryClient.getQueryData(differentPackKey)).toEqual({ items: [] });
      expect(queryClient.getQueryData(differentEnforcementKey)).toEqual({
        items: [],
      });
      expect(fetchList).not.toHaveBeenCalled();
    } finally {
      hook.unmount();
      subscriptions.forEach((unsubscribe) => unsubscribe());
      queryClient.clear();
    }
  });
  it("counts a workflow status change once across both notification channels", () => {
    const client = new QueryClient();
    const key = ["executions", { ruleRef: "core.r", status: "running" }];
    client.setQueryData(key, {
      items: [{ id: 1 }],
      pagination: { total_items: 52, page_size: 50 },
    });
    const hook = renderHook(() => useExecutionStream(), {
      wrapper: ({ children }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    });
    const frame = {
      entity_type: "execution",
      entity_id: 42,
      timestamp: "2026-09-16T17:30:37Z",
      payload: {
        id: 42,
        rule_ref: "core.r",
        workflow_def: 7,
        updated: "2026-09-16T17:30:37.123456Z",
        status: "completed",
        old_status: "running",
      },
      notification_type: "execution_status_changed",
    };
    act(() => {
      notificationHandler?.({
        ...frame,
        notification_type: "workflow_execution_status_changed",
      });
    });
    // The dedicated frame must suffice if the general frame is lost.
    expect(client.getQueryData(key)).toMatchObject({
      pagination: { total_items: 51 },
    });
    act(() => notificationHandler?.(frame));
    expect(client.getQueryData(key)).toMatchObject({
      pagination: { total_items: 51, has_next: true },
    });
    hook.unmount();
    client.clear();
  });

  it("coalesces executor resets and already-counted off-page creations and refreshes after reconnect", async () => {
    vi.useFakeTimers();
    const client = new QueryClient();
    const key = ["executions", { executor: 17 }];
    const created = "2026-09-16T17:30:37Z";
    const snapshot = {
      items: [{ id: 100, created }],
      pagination: { total_items: 2, page_size: 1, has_next: true },
    };
    const refreshed = {
      ...snapshot,
      pagination: { ...snapshot.pagination, total_items: 1, has_next: false },
    };
    const fetchPage = vi
      .fn(async () => refreshed)
      .mockResolvedValueOnce(snapshot);
    const unsubscribe = new QueryObserver(client, {
      queryKey: key,
      initialData: snapshot,
      staleTime: Infinity,
      queryFn: fetchPage,
    }).subscribe(() => {});
    const hook = renderHook(() => useExecutionStream(), {
      wrapper: ({ children }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    });
    try {
      const frame = {
        entity_type: "execution",
        entity_id: 42,
        timestamp: created,
      };
      act(() => {
        notificationHandler?.({
          ...frame,
          notification_type: "execution_created",
          payload: {
            id: 42,
            executor: 17,
            created: "2026-09-16T17:29:00Z",
            status: "scheduled",
          },
        });
      });
      expect(client.getQueryData(key)).toEqual(snapshot);
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(1);
      act(() =>
        notificationHandler?.({
          ...frame,
          notification_type: "execution_status_changed",
          payload: {
            id: 42,
            status: "completed",
            old_status: "running",
            old_executor: 18,
            executor: 18,
          },
        }),
      );
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(1);
      act(() => {
        for (const id of [42, 43]) {
          notificationHandler?.({
            ...frame,
            entity_id: id,
            notification_type: "execution_status_changed",
            payload: {
              id,
              executor: null,
              old_executor: 17,
              status: "requested",
              old_status: "scheduled",
            },
          });
        }
      });
      expect(client.getQueryData(key)).toEqual(snapshot);
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(2);
      expect(client.getQueryData(key)).toEqual(refreshed);
      connected = false;
      hook.rerender();
      connected = true;
      hook.rerender();
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(3);
    } finally {
      hook.unmount();
      unsubscribe();
      client.clear();
      vi.useRealTimers();
    }
  });
  it("recovers the initial connection gap and repairs a stale response that arrives after a live row", async () => {
    vi.useFakeTimers();
    connected = false;
    const client = new QueryClient();
    const key = ["executions", { page: 1 }];
    const initial = { items: [{ id: 10 }], pagination: { total_items: 1 } };
    const afterGap = {
      items: [{ id: 11 }, { id: 10 }],
      pagination: { total_items: 2 },
    };
    const latest = {
      items: [{ id: 12 }, ...afterGap.items],
      pagination: { total_items: 3 },
    };
    let finishSnapshot!: (value: typeof initial) => void;
    const snapshot = new Promise<typeof initial>((resolve) => {
      finishSnapshot = resolve;
    });
    const fetchPage = vi.fn(async () => latest).mockReturnValueOnce(snapshot);
    const unsubscribe = new QueryObserver(client, {
      queryKey: key,
      initialData: initial,
      staleTime: Infinity,
      queryFn: fetchPage,
    }).subscribe(() => {});
    const hook = renderHook(() => useExecutionStream(), {
      wrapper: ({ children }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    });
    try {
      connected = true;
      hook.rerender();
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(1);
      act(() =>
        notificationHandler?.({
          entity_id: 12,
          entity_type: "execution",
          notification_type: "execution_created",
          timestamp: "2026-09-16T17:30:37Z",
          payload: { id: 12 },
        }),
      );
      expect(client.getQueryData(key)).toMatchObject({
        items: [{ id: 12 }, { id: 10 }],
      });
      await act(async () => {
        finishSnapshot(afterGap);
        await snapshot;
      });
      await act(() => vi.advanceTimersByTimeAsync(2000));
      expect(fetchPage).toHaveBeenCalledTimes(2);
      expect(client.getQueryData(key)).toEqual(latest);
    } finally {
      hook.unmount();
      unsubscribe();
      client.clear();
      vi.useRealTimers();
    }
  });
});
