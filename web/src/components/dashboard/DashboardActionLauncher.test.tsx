import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";
import type { ReactNode } from "react";
import { beforeEach, expect, test, vi } from "vitest";
import { ActionsService, DashboardsService } from "@/api";
import { DashboardActionLauncher } from "./DashboardActionLauncher";
import { DashboardLauncherEditor } from "./DashboardLauncherEditor";
import type { DashboardLauncherCardSpec } from "@/types/dashboard";

vi.mock("@/api", () => ({
  ApiError: class extends Error {},
  ActionsService: { searchActions: vi.fn() },
  DashboardsService: {
    getDashboardLauncherSchema: vi.fn(),
    executeDashboardLauncher: vi.fn(),
  },
}));

vi.mock("./DashboardLauncherDialog", () => ({
  DashboardLauncherDialog: ({
    children,
    title,
  }: {
    children: ReactNode;
    title: string;
  }) => (
    <section role="dialog" aria-label={title}>
      {children}
    </section>
  ),
}));

const card: DashboardLauncherCardSpec = {
  id: "refresh",
  title: "Refresh sandbox",
  position: {},
  launcher: {
    action_ref: "salesforce.refresh_sandbox",
    layout: "inline",
    confirm: true,
    inputs: {
      sandbox_name: { mode: "primary", value: "uat" },
      auto_activate: { mode: "advanced", value: false },
      org_credential_key: { mode: "fixed", value: "salesforce.ops" },
    },
  },
};

const target = {
  dashboardRef: "demo.ops",
  dashboardId: 17,
  revision: 3,
  canExecute: true,
};

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(ActionsService.searchActions).mockResolvedValue({
    items: [],
    pagination: {
      page: 1,
      page_size: 20,
      has_next: false,
      has_previous: false,
    },
  });
  vi.mocked(DashboardsService.getDashboardLauncherSchema).mockResolvedValue({
    data: {
      contract: {
        annotated_schema: {
          properties: {
            sandbox_name: { type: "string" },
            auto_activate: { type: "boolean" },
            org_credential_key: { type: "string" },
          },
          required: ["sandbox_name", "org_credential_key"],
        },
      },
      defaults: {},
      secret_inputs: [],
    },
  });
});

function renderCard(target?: {
  dashboardRef: string;
  dashboardId: number;
  revision: number;
  canExecute: boolean;
}) {
  return render(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter>
        <DashboardActionLauncher card={card} target={target} />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

test("launches with one-run overrides, leaves fixed values on the server, and restores defaults", async () => {
  vi.mocked(DashboardsService.executeDashboardLauncher).mockImplementationOnce(
    () =>
      Promise.resolve({
        data: { id: 42 },
        message: "Queue dispatch is unconfirmed.",
      }) as ReturnType<typeof DashboardsService.executeDashboardLauncher>,
  );
  const user = userEvent.setup();
  renderCard(target);

  const sandbox = await screen.findByRole("textbox", { name: "Sandbox name" });
  expect(sandbox).toHaveValue("uat");
  const advanced = screen.getByText("Advanced inputs (1)");
  expect(advanced.closest("details")).not.toHaveAttribute("open");
  await user.click(advanced);
  const activate = screen.getByRole("checkbox", { name: "Auto activate" });
  expect(activate).not.toBeChecked();

  await user.click(screen.getByText("Fixed inputs (1)"));
  expect(screen.getByText("salesforce.ops")).toBeVisible();
  expect(
    screen.queryByRole("textbox", { name: "Org credential key" }),
  ).toBeNull();

  await user.clear(sandbox);
  await user.type(sandbox, "qa2");
  await user.click(activate);
  await user.click(screen.getByRole("button", { name: "Execute" }));
  const review = await screen.findByRole("dialog");
  expect(within(review).getByText("qa2")).toBeVisible();
  await user.click(within(review).getByRole("button", { name: "Execute" }));

  expect(
    DashboardsService.executeDashboardLauncher,
  ).toHaveBeenCalledExactlyOnceWith({
    ref: "demo.ops",
    cardId: "refresh",
    requestBody: {
      dashboard_id: 17,
      expected_revision: 3,
      parameters: { sandbox_name: "qa2", auto_activate: true },
    },
  });
  expect(
    await screen.findByRole("link", { name: "Execution #42" }),
  ).toHaveAttribute("href", "/executions/42");
  expect(screen.getByRole("status")).toHaveTextContent(
    "Queue dispatch is unconfirmed.",
  );
  expect(sandbox).toHaveValue("uat");
  expect(activate).not.toBeChecked();
});

test("links to execution history when the launch response is unavailable", async () => {
  vi.mocked(DashboardsService.executeDashboardLauncher).mockRejectedValueOnce(
    new Error("Connection lost"),
  );
  const user = userEvent.setup();
  renderCard(target);
  await screen.findByRole("textbox", { name: "Sandbox name" });
  await user.click(screen.getByRole("button", { name: "Execute" }));
  const review = await screen.findByRole("dialog");
  await user.click(within(review).getByRole("button", { name: "Execute" }));

  const alert = await within(review).findByRole("alert");
  expect(alert).toHaveTextContent("Could not confirm the launch.");
  expect(
    within(alert).getByRole("link", { name: "execution history" }),
  ).toHaveAttribute("href", "/executions");
  expect(DashboardsService.executeDashboardLauncher).toHaveBeenCalledTimes(1);
});

test("disables execution in an unsaved dashboard preview", async () => {
  renderCard();
  expect(
    await screen.findByRole("textbox", { name: "Sandbox name" }),
  ).toBeDisabled();
  expect(screen.getByRole("button", { name: "Execute" })).toBeDisabled();
  expect(DashboardsService.executeDashboardLauncher).not.toHaveBeenCalled();
});

test("authors save a prefilled primary, an advanced default, and a fixed reference", async () => {
  const user = userEvent.setup();
  const apply = vi.fn();
  render(
    <QueryClientProvider client={new QueryClient()}>
      <DashboardLauncherEditor
        card={{ ...card, launcher: { ...card.launcher, inputs: {} } }}
        onApply={apply}
        onClose={vi.fn()}
        onRemove={vi.fn()}
      />
    </QueryClientProvider>,
  );

  expect(
    await screen.findByRole("combobox", { name: "Sandbox name" }),
  ).toHaveValue("primary");
  await user.click(
    screen.getAllByRole("checkbox", { name: "Pre-fill a default" })[0],
  );
  await user.type(
    screen.getByRole("textbox", { name: "Sandbox name default value" }),
    "uat",
  );
  await user.selectOptions(
    screen.getByRole("combobox", { name: "Auto activate" }),
    "advanced",
  );
  await user.selectOptions(
    screen.getByRole("combobox", { name: "Org credential key" }),
    "fixed",
  );
  await user.type(
    screen.getByRole("textbox", { name: "Org credential key fixed value" }),
    "salesforce.ops",
  );
  await user.selectOptions(
    screen.getByRole("combobox", { name: "Launch layout" }),
    "presets",
  );
  await user.click(screen.getByRole("button", { name: "Apply to dashboard" }));

  expect(apply).toHaveBeenCalledExactlyOnceWith({
    ...card,
    launcher: { ...card.launcher, layout: "presets" },
  });
});
