import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import {
  type ListQueueItemsParams,
  ReferenceVisibility,
  WorkQueueItemStatus,
  WorkQueueBatchMode,
  WorkQueueUpdateStrategy,
} from "@/api/queues";
import { QueueDetailPage } from "./QueueDetailPage";

let currentUser: {
  effective_permissions: Array<{ resource: string; actions: string[] }>;
};
let queueIsAdhoc = true;
let queueEnabled = true;
let queueBatchMode = WorkQueueBatchMode.SINGLE;
let manualDispatchPending = false;
let queueHasLeasedItem = false;
let manualDispatchWaitingForRollout = false;
let manualDispatchWaitingForExecutor = false;
let actionResult: { data?: { data: Record<string, unknown> }; error?: Error };

const updateQueue = {
  isPending: false,
  variables: undefined,
  mutateAsync: vi.fn(),
};
const stepQueue = { isPending: false, mutateAsync: vi.fn() };

vi.mock("@/contexts/AuthContext", () => ({
  useAuth: () => ({ user: currentUser }),
}));

vi.mock("@/hooks/useActions", () => ({
  useAction: () => actionResult,
}));

vi.mock("@/hooks/useQueueStream", () => ({
  useQueueStream: () => ({ isConnected: false }),
}));

vi.mock("@/hooks/useQueues", () => ({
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
        config: {},
      },
    },
    isLoading: false,
    error: null,
  }),
  useQueueItems: (
    _ref: string,
    params: ListQueueItemsParams,
    options?: { enabled?: boolean },
  ) => ({
    data: {
      items:
        queueHasLeasedItem &&
        options?.enabled &&
        params.statuses?.includes(WorkQueueItemStatus.LEASED)
          ? [{ id: 42, status: WorkQueueItemStatus.LEASED }]
          : [],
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
  return render(<QueueDetailPage />, {
    wrapper: ({ children }) => (
      <MemoryRouter initialEntries={["/queues/ops.inbox"]}>
        <Routes>
          <Route path="/queues/:ref" element={children} />
        </Routes>
      </MemoryRouter>
    ),
  });
}

describe("QueueDetailPage", () => {
  beforeEach(() => {
    currentUser = { effective_permissions: [] };
    queueIsAdhoc = true;
    queueEnabled = true;
    queueHasLeasedItem = false;
    stepQueue.isPending = false;
    queueBatchMode = WorkQueueBatchMode.SINGLE;
    manualDispatchPending = false;
    manualDispatchWaitingForRollout = false;
    manualDispatchWaitingForExecutor = false;
    actionResult = {};
    updateQueue.mutateAsync.mockReset();
    stepQueue.mutateAsync.mockReset();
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

  it("keeps Step busy from the request through the last leased item", () => {
    currentUser.effective_permissions = [
      { resource: "queues", actions: ["update"] },
      { resource: "queue_items", actions: ["read"] },
    ];
    queueEnabled = false;
    stepQueue.isPending = true;
    const page = renderPage();
    const step = screen.getByRole("button", { name: "Dispatch next item" });
    expect(step).toBeDisabled();
    expect(step.querySelector(".animate-spin")).toBeInTheDocument();

    stepQueue.isPending = false;
    manualDispatchPending = true;
    page.rerender(<QueueDetailPage />);
    expect(step).toBeDisabled();
    expect(step).toHaveAttribute("aria-busy", "true");

    manualDispatchPending = false;
    queueHasLeasedItem = true;
    page.rerender(<QueueDetailPage />);
    expect(step).toBeDisabled();
    expect(step.querySelector(".animate-spin")).toBeInTheDocument();
    expect(screen.getByRole("status")).toHaveTextContent(
      "Processing queue items",
    );

    queueHasLeasedItem = false;
    page.rerender(<QueueDetailPage />);
    expect(step).toBeEnabled();
    expect(step.querySelector(".animate-spin")).toBeNull();
    expect(step).toHaveAttribute("title", "Dispatch next item");
  });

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
