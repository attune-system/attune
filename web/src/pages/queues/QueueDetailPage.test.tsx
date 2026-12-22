import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  type PaginatedApiResponse,
  type WorkQueueItemResponse,
  ReferenceVisibility,
  WorkQueueItemStatus,
  WorkQueueBatchMode,
  WorkQueueUpdateStrategy,
  WorkQueuesService,
} from "@/api/queues";
import { CancelablePromise } from "@/api/core/CancelablePromise";
import { QueueDetailPage } from "./QueueDetailPage";

let currentUser: {
  effective_permissions: Array<{ resource: string; actions: string[] }>;
};
let queueIsAdhoc = true;
let queueEnabled = true;
let queueBulkConfigured = false;
let queueBatchMode = WorkQueueBatchMode.SINGLE;
let manualDispatchPending = false;
let queueStreamConnected = true;
let manualDispatchWaitingForRollout = false;
let manualDispatchWaitingForExecutor = false;
let actionResult: { data?: { data: Record<string, unknown> }; error?: Error };

const updateQueue = {
  isPending: false,
  variables: undefined,
  mutateAsync: vi.fn(),
};
const stepQueue = { isPending: false, mutateAsync: vi.fn() };
const listQueueItems = vi.spyOn(WorkQueuesService, "listQueueItems");
const emptyItems: PaginatedApiResponse<WorkQueueItemResponse> = {
  items: [],
  pagination: { page: 1, page_size: 1 },
};
const leasedItems: typeof emptyItems = {
  ...emptyItems,
  items: [
    {
      id: 42,
      queue: 1,
      queue_ref: "ops.inbox",
      priority: 0,
      status: WorkQueueItemStatus.LEASED,
      payload: {},
      metadata: {},
      enqueue_source: "api",
      attempt_count: 1,
      created: "2026-09-01T00:00:00Z",
      updated: "2026-09-01T00:00:00Z",
    },
  ],
};

vi.mock("@/contexts/AuthContext", () => ({
  useAuth: () => ({ user: currentUser }),
}));

vi.mock("@/hooks/useActions", () => ({
  useAction: () => actionResult,
}));

vi.mock("@/hooks/useQueueStream", () => ({
  useQueueStream: () => ({ isConnected: queueStreamConnected }),
}));

vi.mock("@/hooks/useQueues", async (importOriginal) => ({
  useQueueLeasedItems: (
    await importOriginal<typeof import("@/hooks/useQueues")>()
  ).useQueueLeasedItems,
  useQueue: () => ({
    data: {
      data: {
        id: 1,
        ref: "ops.inbox",
        pack_ref: "ops",
        is_adhoc: queueIsAdhoc,
        label: "Operations inbox",
        description: "Incoming operational work",
        enabled: queueEnabled,
        manual_dispatch_pending: manualDispatchPending,
        manual_dispatch_waiting_for_rollout: manualDispatchWaitingForRollout,
        manual_dispatch_waiting_for_executor: manualDispatchWaitingForExecutor,
        accepting_new_items: true,
        dispatch_action_ref: "ops.process_item",
        trace_tag_template: null,
        reference_visibility: ReferenceVisibility.PUBLIC,
        reference_allowed_pack_refs: [],
        created: "2026-09-01T00:00:00Z",
        updated: "2026-09-01T00:00:00Z",
        default_priority: 0,
        allow_pending_update: false,
        update_strategy: WorkQueueUpdateStrategy.IMMUTABLE,
        batch_mode: queueBatchMode,
        item_schema: {},
        action_params: {},
        config: queueBulkConfigured
          ? { dispatch: { bulk: { action_ref: "ops.sweep", threshold: 10 } } }
          : {},
      },
    },
    isLoading: false,
    error: null,
  }),
  useQueueItems: () => ({
    data: {
      items: [],
      pagination: {
        page: 1,
        page_size: 20,
        total_items: 0,
        total_pages: 0,
        has_previous: false,
        has_next: false,
      },
    },
    isLoading: false,
    isFetching: false,
    error: null,
  }),
  useUpdateQueue: () => updateQueue,
  useStepQueue: () => stepQueue,
  useDeleteQueue: () => ({ isPending: false, mutateAsync: vi.fn() }),
  useDeleteQueueItem: () => ({ isPending: false, mutateAsync: vi.fn() }),
  usePreviewQueueItemsBySelector: () => ({
    isPending: false,
    mutateAsync: vi.fn(),
  }),
  useApplyQueueItemsBySelector: () => ({
    isPending: false,
    mutateAsync: vi.fn(),
  }),
}));

function renderPage() {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: Infinity } },
  });
  return render(<QueueDetailPage />, {
    wrapper: ({ children }) => (
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={["/queues/ops.inbox"]}>
          <Routes>
            <Route path="/queues/:ref" element={children} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>
    ),
  });
}

describe("QueueDetailPage", () => {
  beforeEach(() => {
    currentUser = { effective_permissions: [] };
    queueIsAdhoc = true;
    queueEnabled = true;
    queueBulkConfigured = false;
    queueStreamConnected = true;
    stepQueue.isPending = false;
    queueBatchMode = WorkQueueBatchMode.SINGLE;
    manualDispatchPending = false;
    manualDispatchWaitingForRollout = false;
    manualDispatchWaitingForExecutor = false;
    actionResult = {};
    updateQueue.mutateAsync.mockReset();
    stepQueue.mutateAsync.mockReset();
    listQueueItems.mockReset().mockResolvedValue(emptyItems);
  });

  it("shows the dispatch action ref, metadata, and detail link when readable", () => {
    actionResult = {
      data: {
        data: {
          ref: "ops.process_item",
          label: "Process inbox item",
          description: "Routes one inbox item to the operations workflow.",
          param_schema: {},
        },
      },
    };

    renderPage();

    expect(screen.getByText("ops.process_item")).toBeInTheDocument();
    expect(
      screen.getByRole("link", { name: "Process inbox item" }),
    ).toHaveAttribute("href", "/actions/ops.process_item");
    expect(
      screen.getByText("Routes one inbox item to the operations workflow."),
    ).toBeInTheDocument();
  });

  it("keeps queue detail usable when the action lookup fails", () => {
    actionResult = { error: new Error("Forbidden") };

    renderPage();

    expect(screen.getByText("ops.process_item")).toBeInTheDocument();
    expect(
      screen.getByText("Action details are not available."),
    ).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: /process item/i })).toBeNull();
  });

  it("shows edit only for API-managed queues with queues:update", () => {
    currentUser = {
      effective_permissions: [{ resource: "queues", actions: ["update"] }],
    };

    renderPage();

    expect(screen.getByRole("link", { name: "Edit Queue" })).toHaveAttribute(
      "href",
      "/queues/ops.inbox/edit",
    );
  });

  it("keeps operational controls enabled for authorized pack-managed queues", () => {
    currentUser = {
      effective_permissions: [{ resource: "queues", actions: ["update"] }],
    };
    queueIsAdhoc = false;

    renderPage();

    expect(screen.queryByRole("link", { name: "Edit Queue" })).toBeNull();
    expect(
      screen.getByRole("switch", { name: "Processing enabled" }),
    ).toBeEnabled();
    expect(
      screen.getByRole("switch", { name: "Accepting items" }),
    ).toBeEnabled();
  });

  it("hides edit and disables operational controls without queues:update", () => {
    queueEnabled = false;
    renderPage();

    expect(screen.queryByRole("link", { name: "Edit Queue" })).toBeNull();
    expect(
      screen.getByRole("switch", { name: "Processing enabled" }),
    ).toBeDisabled();
    expect(
      screen.queryByRole("button", { name: "Dispatch next item" }),
    ).toBeNull();
  });

  it("requests a single dispatch for a disabled pack-managed queue", async () => {
    currentUser.effective_permissions = [
      { resource: "queues", actions: ["update"] },
    ];
    queueEnabled = false;
    queueIsAdhoc = false;
    renderPage();

    await userEvent.click(
      screen.getByRole("button", { name: "Dispatch next item" }),
    );
    expect(stepQueue.mutateAsync).toHaveBeenCalledExactlyOnceWith("ops.inbox");
    expect(updateQueue.mutateAsync).not.toHaveBeenCalled();
  });

  it("requests a bulk run through its own queue control", async () => {
    currentUser.effective_permissions = [
      { resource: "queues", actions: ["update"] },
    ];
    queueEnabled = false;
    queueBulkConfigured = true;
    renderPage();
    await userEvent.click(screen.getByRole("button", { name: "Run bulk now" }));
    expect(stepQueue.mutateAsync).toHaveBeenCalledExactlyOnceWith({
      ref: "ops.inbox",
      bulk: true,
    });
  });

  it.each([
    ["a leased item", leasedItems],
    ["no leased items", emptyItems],
  ] as const)(
    "waits for a fresh lease read after dispatch returns %s",
    async (_, result) => {
      currentUser.effective_permissions = [
        { resource: "queues", actions: ["update"] },
        { resource: "queue_items", actions: ["read"] },
      ];
      queueEnabled = false;
      const page = renderPage();
      const step = screen.getByRole("button", { name: "Dispatch next item" });
      await waitFor(() => expect(step).toBeEnabled());

      stepQueue.isPending = true;
      page.rerender(<QueueDetailPage />);
      expect(step).toBeDisabled();
      expect(step.querySelector(".animate-spin")).toBeInTheDocument();

      stepQueue.isPending = false;
      manualDispatchPending = true;
      page.rerender(<QueueDetailPage />);
      expect(step).toBeDisabled();
      expect(step).toHaveAttribute("aria-busy", "true");

      let finishLeaseRead!: (items: typeof emptyItems) => void;
      listQueueItems.mockImplementationOnce(
        () =>
          new CancelablePromise((resolve) => {
            finishLeaseRead = resolve;
          }),
      );
      manualDispatchPending = false;
      page.rerender(<QueueDetailPage />);
      await waitFor(() => expect(listQueueItems).toHaveBeenCalledTimes(2));
      expect(step).toHaveAttribute("aria-busy", "true");
      expect(step.querySelector(".animate-spin")).toBeInTheDocument();
      expect(step).toBeDisabled();

      finishLeaseRead(result);
      if (result.items.length) {
        expect(await screen.findByText("Processing queue items")).toBeVisible();
        expect(step).toBeDisabled();
      } else {
        await waitFor(() => expect(step).toBeEnabled());
        expect(step.querySelector(".animate-spin")).toBeNull();
        expect(step).toHaveAttribute("title", "Dispatch next item");
      }
    },
  );

  it.each([true, false])(
    "reconciles a missed lease completion (initially connected: %s)",
    async (connected) => {
      currentUser.effective_permissions = [
        { resource: "queues", actions: ["update"] },
        { resource: "queue_items", actions: ["read"] },
      ];
      queueEnabled = false;
      queueStreamConnected = connected;
      listQueueItems.mockResolvedValueOnce(leasedItems);
      const page = renderPage();
      expect(await screen.findByText("Processing queue items")).toBeVisible();
      const step = screen.getByRole("button", { name: "Dispatch next item" });
      expect(step).toBeDisabled();

      queueStreamConnected = true;
      page.rerender(<QueueDetailPage />);
      await waitFor(() => expect(step).toBeEnabled(), { timeout: 4000 });
      expect(listQueueItems).toHaveBeenLastCalledWith({
        ref: "ops.inbox",
        statuses: [WorkQueueItemStatus.LEASED],
        pageSize: 1,
      });
    },
  );

  it("shows a waiting state while a batch step is pending", () => {
    currentUser.effective_permissions = [
      { resource: "queues", actions: ["update"] },
    ];
    queueEnabled = false;
    queueBatchMode = WorkQueueBatchMode.BATCH;
    manualDispatchPending = true;
    renderPage();

    expect(
      screen.getByRole("button", { name: "Dispatch next batch" }),
    ).toBeDisabled();
    expect(screen.getByText("Waiting to dispatch")).toBeInTheDocument();
  });

  it.each([
    ["rollout", "Waiting for runtime services to be ready"],
    ["executor", "Waiting for a compatible executor"],
  ])("explains when a pending step is waiting for %s", (wait, message) => {
    currentUser.effective_permissions = [
      { resource: "queues", actions: ["update"] },
    ];
    queueIsAdhoc = false;
    queueEnabled = false;
    manualDispatchPending = true;
    manualDispatchWaitingForRollout = wait === "rollout";
    manualDispatchWaitingForExecutor = wait === "executor";
    renderPage();

    expect(screen.getByRole("status")).toHaveTextContent(message);
  });
});
