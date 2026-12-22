import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  WorkQueueBatchMode,
  WorkQueueUpdateStrategy,
  ReferenceVisibility,
  type WorkQueueResponse,
} from "@/api/queues";
import { CancelablePromise } from "@/api/core/CancelablePromise";
import { SchemaTypesService } from "@/api/services/SchemaTypesService";
import { QueuesService } from "@/api/services/QueuesService";
import QueueForm from "./QueueForm";

const update = vi.hoisted(() => ({ isPending: false, mutateAsync: vi.fn() }));
vi.mock("@/hooks/useQueues", () => ({
  useCreateQueue: () => update,
  useUpdateQueue: () => update,
}));
vi.mock("@/hooks/usePacks", () => ({
  usePacks: () => ({ data: { items: [] } }),
}));
vi.mock("@/hooks/useActions", () => {
  const primary = { message: { type: "string" } };
  const bulk = {
    records: { type: "array", required: true },
    source: { type: "string" },
  };
  return {
    useActions: () => ({ data: { items: [] } }),
    useAction: (ref: string) => ({
      data: {
        data: { param_schema: ref === "ops.process_backlog" ? bulk : primary },
      },
      isFetching: false,
    }),
  };
});

afterEach(() => vi.restoreAllMocks());

function queue(separate?: boolean): WorkQueueResponse {
  return {
    id: 1,
    ref: "adhoc.inbox",
    label: "Inbox",
    dispatch_action_ref: "ops.process",
    enabled: true,
    manual_dispatch_pending: false,
    manual_dispatch_waiting_for_rollout: false,
    manual_dispatch_waiting_for_executor: false,
    accepting_new_items: true,
    is_adhoc: true,
    default_priority: 0,
    allow_pending_update: false,
    batch_mode: WorkQueueBatchMode.BATCH,
    update_strategy: WorkQueueUpdateStrategy.IMMUTABLE,
    reference_visibility: ReferenceVisibility.PUBLIC,
    reference_allowed_pack_refs: [],
    created: "2026-10-15T00:00:00Z",
    updated: "2026-10-15T00:00:00Z",
    item_schema: {},
    action_params: {},
    config: {
      dispatch: {
        ...(separate === undefined ? {} : { separate_requesters: separate }),
        batch_size: { source: "literal", value: 16 },
      },
    },
  };
}

describe("QueueForm requester grouping", () => {
  beforeEach(() => {
    update.mutateAsync.mockReset();
    update.mutateAsync.mockResolvedValue({});
  });

  it.each([undefined, false, true])(
    "shows the effective grouping without opening advanced configuration: %s",
    (separate) => {
      render(
        <MemoryRouter>
          <QueueForm initialData={queue(separate)} isEditing />
        </MemoryRouter>,
      );
      expect(
        screen.getByRole("combobox", { name: "Requester grouping" }),
      ).toHaveValue(separate ? "separate" : "aggregate");
      expect(
        screen.getByRole("button", { name: /Advanced queue config/ }),
      ).toHaveAttribute("aria-expanded", "false");
    },
  );

  it.each([false, true])(
    "saves an explicit grouping choice: %s",
    async (separate) => {
      render(
        <MemoryRouter>
          <QueueForm initialData={queue(!separate)} isEditing />
        </MemoryRouter>,
      );
      fireEvent.change(
        screen.getByRole("combobox", { name: "Requester grouping" }),
        { target: { value: separate ? "separate" : "aggregate" } },
      );
      fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
      await waitFor(() => expect(update.mutateAsync).toHaveBeenCalled());
      expect(update.mutateAsync).toHaveBeenCalledWith(
        expect.objectContaining({
          data: expect.objectContaining({
            config: expect.objectContaining({
              dispatch: expect.objectContaining({
                separate_requesters: separate,
                batch_size: { source: "literal", value: 16 },
              }),
            }),
          }),
        }),
      );
    },
  );
  it("loads and saves the bulk threshold alongside the primary batch size", async () => {
    const initialData = queue();
    initialData.config = {
      dispatch: {
        bulk: { action_ref: "ops.process_backlog", threshold: 20 },
        batch_size: { source: "literal", value: 16 },
      },
    };
    render(
      <MemoryRouter>
        <QueueForm initialData={initialData} isEditing />
      </MemoryRouter>,
    );
    const threshold = screen.getByRole("spinbutton", {
      name: "Bulk dispatch threshold",
    });
    expect(threshold).toHaveValue(20);
    fireEvent.change(threshold, { target: { value: "40" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() => expect(update.mutateAsync).toHaveBeenCalled());
    expect(update.mutateAsync).toHaveBeenCalledWith(
      expect.objectContaining({
        data: expect.objectContaining({
          config: expect.objectContaining({
            dispatch: expect.objectContaining({
              bulk: { action_ref: "ops.process_backlog", threshold: 40 },
              batch_size: { source: "literal", value: 16 },
            }),
          }),
        }),
      }),
    );
  });
  it("saves the bounded run size and reports missing queue permissions", async () => {
    vi.spyOn(QueuesService, "previewBulkPermissions").mockImplementation(
      () =>
        new CancelablePromise((resolve) =>
          resolve({ data: { missing: ["queue_items:update"] } }),
        ),
    );
    const initialData = queue();
    initialData.permission_set_refs = ["ops.bulk_items"];
    initialData.config = {
      dispatch: {
        batch_size: { source: "literal", value: 1000 },
        bulk: {
          action_ref: "ops.process_backlog",
          threshold: 50000,
          delivery: "api",
        },
      },
    };
    render(
      <MemoryRouter>
        <QueueForm initialData={initialData} isEditing />
      </MemoryRouter>,
    );
    expect(screen.getByText("ops.bulk_items")).toBeInTheDocument();
    fireEvent.change(
      screen.getByRole("spinbutton", { name: "Items per bulk run" }),
      { target: { value: "1000" } },
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Check bulk permissions" }),
    );
    expect(
      await screen.findByText("Missing queue_items:update on this queue."),
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(update.mutateAsync).toHaveBeenCalledWith(
        expect.objectContaining({
          data: expect.objectContaining({
            config: expect.objectContaining({
              dispatch: expect.objectContaining({
                batch_size: { source: "literal", value: 1000 },
                bulk: {
                  action_ref: "ops.process_backlog",
                  threshold: 50000,
                  delivery: "api",
                  max_items_per_run: 1000,
                },
              }),
            }),
          }),
        }),
      ),
    );
  });

  it("edits the bulk action schema separately and templates a different parameter with the backlog", async () => {
    vi.spyOn(SchemaTypesService, "previewSchema").mockImplementation(
      ({ requestBody }) =>
        new CancelablePromise<
          Awaited<ReturnType<typeof SchemaTypesService.previewSchema>>
        >((resolve) =>
          resolve({
            data: {
              semantic_digest: "queue-parameter-preview",
              contract: {
                annotated_schema: {
                  type: "object",
                  properties: {
                    ...(requestBody.schema as Record<string, unknown>),
                  },
                  required: ["records"],
                },
              },
            },
          }),
        ),
    );
    const initialData = queue();
    initialData.action_params = { message: "one item" };
    initialData.config = {
      dispatch: {
        bulk: {
          action_ref: "ops.process_backlog",
          threshold: 20,
          action_params: { source: "orders" },
        },
      },
    };
    render(
      <MemoryRouter>
        <QueueForm initialData={initialData} isEditing />
      </MemoryRouter>,
    );
    expect(
      screen.getByRole("checkbox", {
        name: "Customize bulk action parameters",
      }),
    ).toBeChecked();
    expect(
      await screen.findByRole("textbox", { name: "/message" }),
    ).toHaveValue("one item");
    expect(await screen.findByRole("textbox", { name: "/source" })).toHaveValue(
      "orders",
    );
    fireEvent.click(
      await screen.findByRole("button", { name: "Use template for /records" }),
    );
    expect(screen.getByRole("textbox", { name: "/records" })).toHaveValue(
      "{{ items }}",
    );
    fireEvent.click(screen.getByRole("button", { name: "Save Changes" }));
    await waitFor(() =>
      expect(update.mutateAsync).toHaveBeenCalledWith(
        expect.objectContaining({
          data: expect.objectContaining({
            action_params: { message: "one item" },
            config: expect.objectContaining({
              dispatch: expect.objectContaining({
                bulk: {
                  action_ref: "ops.process_backlog",
                  threshold: 20,
                  action_params: { records: "{{ items }}", source: "orders" },
                },
              }),
            }),
          }),
        }),
      ),
    );
  });
});
