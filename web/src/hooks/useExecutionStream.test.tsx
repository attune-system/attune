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

let notificationHandler: NotificationHandler | undefined;

vi.mock("@/contexts/WebSocketContext", () => ({
  useEntityNotifications: (
    _entityType: string,
    handler: NotificationHandler,
  ) => {
    notificationHandler = handler;
    return { connected: true };
  },
}));

beforeEach(() => {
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
      { traceTag: "event.core.timer.42", executor: 17 },
    ];
    const differentTagKey = ["executions", { traceTag: "different.tag" }];
    const differentExecutorKey = ["executions", { executor: 18 }];
    const fetchList = vi.fn(async () => ({ items: [] }));
    const subscriptions = [
      unfilteredKey,
      matchingKey,
      differentTagKey,
      differentExecutorKey,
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
      expect(fetchList).not.toHaveBeenCalled();
    } finally {
      hook.unmount();
      subscriptions.forEach((unsubscribe) => unsubscribe());
      queryClient.clear();
    }
  });
});
