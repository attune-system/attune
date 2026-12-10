import {
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, useLocation, useNavigate } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";
import ExecutionsPage from "./ExecutionsPage";

const useExecutions = vi.fn().mockReturnValue({
  data: {
    items: [],
    pagination: { has_next: true, total_items: 200 },
  },
});

vi.mock("@/hooks/useExecutions", () => ({
  useExecutions: (...args: unknown[]) => useExecutions(...args),
}));
vi.mock("@/hooks/useExecutionStream", () => ({
  useExecutionStream: () => ({ isConnected: false }),
}));
vi.mock("@/hooks/useFilterSuggestions", () => ({
  useFilterSuggestions: () => ({
    packNames: [],
    ruleRefs: [],
    actionRefs: [],
    triggerRefs: [],
    workflowActionRefs: [],
  }),
  useMergedSuggestions: () => [],
}));

function LocationControls() {
  const { search } = useLocation();
  const navigate = useNavigate();
  return (
    <>
      <output aria-label="Current query">{search}</output>
      <button onClick={() => navigate(-1)}>Back</button>
    </>
  );
}

function params() {
  return new URLSearchParams(
    screen.getByLabelText("Current query").textContent ?? "",
  );
}

describe("ExecutionsPage", () => {
  it("ignores page numbers whose offset exceeds the API range", () => {
    render(
      <MemoryRouter
        initialEntries={["/executions?action_ref=core.echo&page=100000000"]}
      >
        <ExecutionsPage />
      </MemoryRouter>,
    );

    expect(useExecutions).toHaveBeenLastCalledWith(
      expect.objectContaining({ actionRef: "core.echo", page: 1 }),
    );
  });

  it("round-trips multiple statuses, edits aliases, and restores pagination", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter
        initialEntries={[
          "/executions?action=core.echo&status=running&status=failed&page=2&context=keep",
        ]}
      >
        <LocationControls />
        <ExecutionsPage />
      </MemoryRouter>,
    );

    const action = screen.getByPlaceholderText("e.g., core.echo or core.*");
    const status = screen.getByRole("button", { name: "Status" });
    expect(action).toHaveValue("core.echo");
    expect(status).toHaveTextContent("Running");
    expect(status).toHaveTextContent("Failed");
    expect(useExecutions).toHaveBeenLastCalledWith(
      expect.objectContaining({ actionRef: "core.echo", page: 2 }),
    );

    await user.click(within(status).getByText("Failed"));
    expect(params().getAll("status")).toEqual(["running"]);
    expect(params().has("page")).toBe(false);
    await waitFor(() =>
      expect(useExecutions).toHaveBeenLastCalledWith(
        expect.objectContaining({ page: 1, status: "running" }),
      ),
    );

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(status).toHaveTextContent("Failed");
    expect(params().get("page")).toBe("2");

    fireEvent.change(action, { target: { value: "core.sleep" } });
    expect(params().get("action_ref")).toBe("core.sleep");
    expect(params().has("action")).toBe(false);
    expect(params().getAll("status")).toEqual(["running", "failed"]);
    expect(params().has("page")).toBe(false);
    await waitFor(() =>
      expect(useExecutions).toHaveBeenLastCalledWith(
        expect.objectContaining({ actionRef: "core.sleep", page: 1 }),
      ),
    );

    await user.click(screen.getAllByRole("button", { name: "Next" })[0]);
    expect(params().get("page")).toBe("2");
    await user.click(
      screen.getAllByRole("button", { name: "Clear Filters" })[0],
    );
    expect(params().toString()).toBe("context=keep");
  });
});
