import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { workflowRecoveryLineageKey } from "@/hooks/useExecutions";
import WorkflowRecoveryDialog from "./WorkflowRecoveryDialog";

const services = vi.hoisted(() => ({
  previewWorkflowRecovery: vi.fn(),
  confirmWorkflowRecovery: vi.fn(),
  getWorkflowRecoveryLineage: vi.fn(),
}));
vi.mock("@/api", () => ({ ExecutionsService: services }));

function renderDialog(cancelled = false) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 30_000 } },
  });
  client.setQueryData(workflowRecoveryLineageKey(42), { data: {} });
  const onClose = vi.fn();
  render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <WorkflowRecoveryDialog
          executionId={42}
          cancelled={cancelled}
          onClose={onClose}
        />
      </MemoryRouter>
    </QueryClientProvider>,
  );
  return onClose;
}

describe("workflow recovery preview", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    services.getWorkflowRecoveryLineage.mockResolvedValue({
      data: { recovered_by: 45 },
    });
  });

  it("warns about possible effects and acknowledges every replay when the operator starts recovery", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        preview_token: "test-preview",
        idempotency_key: "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51",
        selected_task: "send",
        workflow_release_id: 10,
        active_release_id: 11,
        reused_input_paths: [],
        retry_count: 1,
        tasks: [
          {
            task: "prepare",
            action_ref: "test.prepare",
            release_id: 10,
            reused_execution_id: 43,
            output_paths: ["/manifest"],
            transition_execution_id: 39,
            transition_output_paths: ["/receipt"],
          },
          {
            task: "send",
            action_ref: "test.send",
            release_id: 10,
            output_paths: [],
            startup_retry_count: 1,
          },
          {
            task: "archive",
            action_ref: "test.archive",
            release_id: 10,
            output_paths: [],
            startup_retry_count: 0,
          },
        ],
        uncertain_attempts: [
          {
            task: "prepare",
            execution_id: 41,
            status: "failed",
            reason: "outcome_unverified",
            updated: "2026-12-13T01:00:00Z",
            will_retry_task: false,
          },
          {
            task: "send",
            execution_id: 40,
            status: "timeout",
            reason: "timed_out",
            updated: "2026-12-13T00:50:00Z",
            will_retry_task: true,
          },
          {
            task: "archive",
            execution_id: 44,
            item_index: 1,
            status: "timeout",
            reason: "timed_out",
            updated: "2026-12-13T01:05:00Z",
            will_retry_task: true,
          },
        ],
      },
    });
    services.confirmWorkflowRecovery.mockResolvedValue({
      data: { execution_id: 45 },
    });
    const close = renderDialog();
    const start = await screen.findByRole("button", { name: "Start recovery" });
    expect(start).toBeEnabled();
    expect(
      screen.getByText("Continuing can repeat external effects."),
    ).toBeVisible();
    expect(
      screen.getByRole("link", { name: "View result #43" }),
    ).toHaveAttribute("href", "/executions/43");
    expect(
      screen.getByRole("link", { name: "View transition result #39" }),
    ).toHaveAttribute("href", "/executions/39");
    expect(screen.getByText("/receipt")).toBeVisible();
    expect(screen.getByText(/active pack release is #11/)).toBeVisible();
    expect(screen.getByText("send, archive")).toBeVisible();
    expect(screen.getAllByText(/Runs at startup/)).toHaveLength(2);
    expect(
      screen.getByRole("link", { name: /archive.*item or batch 2/ }),
    ).toHaveAttribute("href", "/executions/44");
    const user = userEvent.setup();
    await user.click(start);
    await waitFor(() => expect(close).toHaveBeenCalledOnce());
    expect(services.confirmWorkflowRecovery).toHaveBeenCalledWith({
      id: 42,
      requestBody: {
        preview_token: "test-preview",
        idempotency_key: "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51",
        task: "send",
        acknowledged_attempts: [40, 44],
      },
    });
  });

  it("shows the cancellation reason without a start control", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        unavailable_reason: "cancellation_boundary_unproven",
        reused_input_paths: [],
        tasks: [],
        uncertain_attempts: [],
      },
    });
    renderDialog(true);
    expect(
      await screen.findByText(
        /could not verify where the cancelled workflow can continue/,
      ),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Continue workflow" }),
    ).toBeNull();
  });

  it("explains when the original queue lease is no longer held", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        unavailable_reason: "queue_lease_unavailable",
        reused_input_paths: [],
        tasks: [],
        uncertain_attempts: [],
      },
    });
    renderDialog(true);
    expect(
      await screen.findByText(
        /The original queue item lease expired or was released/,
      ),
    ).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Continue workflow" }),
    ).toBeNull();
  });

  it("links verified cache results to their distinct source attempts", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        selected_task: "report",
        reused_input_paths: [],
        uncertain_attempts: [],
        tasks: [
          {
            task: "cached",
            action_ref: "test.cached",
            release_id: 10,
            externally_verified: true,
            reused_execution_id: 44,
            output_paths: ["/receipt"],
            transition_execution_id: 43,
            transition_output_paths: ["/confirmation"],
          },
        ],
      },
    });
    renderDialog();
    expect(
      await screen.findByRole("link", { name: "View transition attempt #43" }),
    ).toHaveAttribute("href", "/executions/43");
    expect(
      screen.getByRole("link", { name: "View attempt #44" }),
    ).toHaveAttribute("href", "/executions/44");
  });

  it("blocks confirmation while an earlier attempt has no shutdown evidence", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        unavailable_reason: "attempt_still_unsettled",
        reused_input_paths: [],
        tasks: [],
        uncertain_attempts: [],
      },
    });
    renderDialog();
    expect(
      await screen.findByText(
        /could not verify that an earlier task attempt stopped/,
      ),
    ).toBeVisible();
    expect(screen.queryByRole("button", { name: "Start recovery" })).toBeNull();
  });

  it("verifies signed outcomes and confirms with the exact submitted evidence", async () => {
    services.previewWorkflowRecovery
      .mockResolvedValueOnce({
        data: {
          unavailable_reason: "reconciliation_required",
          tasks: [],
          uncertain_attempts: [],
          reconciliation_challenges: [
            {
              execution_id: 44,
              account: "billing-production",
              operation: "payment-42",
              challenge: "attempt-challenge",
              item_index: 0,
            },
          ],
        },
      })
      .mockResolvedValueOnce({
        data: {
          preview_token: "verified-preview",
          idempotency_key: "test-key",
          selected_task: "send",
          workflow_release_id: 10,
          reused_input_paths: [],
          uncertain_attempts: [],
          tasks: [
            {
              task: "send",
              action_ref: "test.send",
              release_id: 10,
              reused_execution_id: 44,
              externally_verified: true,
              output_paths: ["/confirmation"],
            },
          ],
        },
      });
    services.confirmWorkflowRecovery.mockResolvedValue({
      data: { execution_id: 45 },
    });
    renderDialog();
    const user = userEvent.setup();
    const evidenceInput = await screen.findByLabelText(
      "Signed provider outcomes",
    );
    expect(screen.getByText("attempt-challenge")).toBeVisible();
    expect(screen.getByText(/Item or batch 1/)).toBeVisible();
    await user.type(evidenceInput, "statement.signature");
    await user.click(screen.getByRole("button", { name: "Verify outcomes" }));
    expect(services.previewWorkflowRecovery).toHaveBeenLastCalledWith({
      id: 42,
      requestBody: { reconciliation: ["statement.signature"] },
    });
    expect(
      await screen.findByText(/Use verified provider result/),
    ).toBeVisible();
    expect(screen.getByText(/will render the workflow output/)).toBeVisible();
    expect(
      screen.queryByText(/attempts under its original retry policy/),
    ).toBeNull();
    const start = screen.getByRole("button", { name: "Start recovery" });
    await user.clear(screen.getByLabelText("Signed provider outcomes"));
    await user.type(
      screen.getByLabelText("Signed provider outcomes"),
      "different.signature",
    );
    expect(start).toBeDisabled();
    await user.clear(screen.getByLabelText("Signed provider outcomes"));
    await user.type(
      screen.getByLabelText("Signed provider outcomes"),
      "statement.signature",
    );
    await user.click(start);
    expect(services.confirmWorkflowRecovery).toHaveBeenCalledWith({
      id: 42,
      requestBody: {
        task: "send",
        preview_token: "verified-preview",
        idempotency_key: "test-key",
        acknowledged_attempts: [],
        reconciliation: ["statement.signature"],
      },
    });
  });

  it("explains the outcome required before asking for a fresh approval", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        unavailable_reason: "reconciliation_required",
        tasks: [],
        uncertain_attempts: [{ reason: "approval_request_reissued" }],
        reconciliation_challenges: [
          {
            execution_id: 44,
            account: "deployments",
            operation: "deploy-42",
            challenge: "guard-challenge",
          },
        ],
      },
    });
    renderDialog(true);
    expect(await screen.findByText("not_applied")).toBeVisible();
    expect(screen.getByText(/will wait for a new approval/)).toBeVisible();
    expect(
      screen.queryByRole("button", { name: "Continue workflow" }),
    ).toBeNull();
  });

  it("shows the queue lease deadline and confirms continuation from the unlaunched task", async () => {
    const deadline = "2026-12-14T18:30:00Z";
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        preview_token: "cancelled-preview",
        idempotency_key: "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51",
        selected_task: "send",
        workflow_release_id: 10,
        queue_lease_expires_at: deadline,
        reused_input_paths: [],
        uncertain_attempts: [],
        tasks: [],
      },
    });
    services.confirmWorkflowRecovery.mockResolvedValue({
      data: { execution_id: 45 },
    });
    const close = renderDialog(true);
    const start = await screen.findByRole("button", {
      name: "Continue workflow",
    });
    expect(
      screen.getByRole("heading", { name: "Continue cancelled workflow" }),
    ).toBeVisible();
    expect(screen.getByText(/before the queue lease expires at/)).toBeVisible();
    expect(
      screen.getByText(new Date(deadline).toLocaleString()),
    ).toHaveAttribute("datetime", deadline);
    expect(start).toBeEnabled();
    const user = userEvent.setup();
    await user.click(start);
    await waitFor(() => expect(close).toHaveBeenCalledOnce());
    expect(services.confirmWorkflowRecovery).toHaveBeenCalledWith({
      id: 42,
      requestBody: {
        preview_token: "cancelled-preview",
        idempotency_key: "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51",
        task: "send",
        acknowledged_attempts: [],
      },
    });
  });

  it("confirms admission in place when the operator cannot read the linked run", async () => {
    services.previewWorkflowRecovery.mockResolvedValue({
      data: {
        preview_token: "test-preview",
        idempotency_key: "7c90e840-e9b1-4e02-98c7-bd8dbb3cef51",
        selected_task: "send",
        workflow_release_id: 10,
        reused_input_paths: [],
        uncertain_attempts: [],
        tasks: [],
      },
    });
    services.confirmWorkflowRecovery.mockResolvedValue({
      data: { execution_id: 45 },
    });
    services.getWorkflowRecoveryLineage.mockResolvedValue({ data: {} });
    const close = renderDialog();
    const user = userEvent.setup();
    await user.click(
      await screen.findByRole("button", { name: "Start recovery" }),
    );
    expect(await screen.findByText("Recovery #45 was admitted.")).toBeVisible();
    expect(close).not.toHaveBeenCalled();
    expect(screen.queryByRole("button", { name: "Start recovery" })).toBeNull();
  });
});
