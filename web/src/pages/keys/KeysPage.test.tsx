import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import {
  BrowserRouter,
  MemoryRouter,
  useLocation,
  useNavigate,
} from "react-router-dom";
import { describe, expect, it, vi } from "vitest";
import KeysPage from "./KeysPage";

vi.mock("@/hooks/useKeys", () => ({
  useKeys: () => ({
    data: {
      items: [
        {
          id: 1,
          ref: "pack.core.api_token",
          local_ref: "api_token",
          owner_type: "pack",
          owner: "core",
          name: "API token",
          encrypted: true,
          created: "2026-09-01T12:00:00Z",
        },
      ],
      pagination: { total_items: 1 },
    },
    isLoading: false,
    error: null,
  }),
  useDeleteKey: () => ({ mutateAsync: vi.fn() }),
}));

vi.mock("@/components/executions/Pagination", () => ({
  default: () => null,
}));

function LocationControls() {
  const location = useLocation();
  const navigate = useNavigate();
  return (
    <>
      <output aria-label="Current URL">
        {location.search}
        {location.hash}
      </output>
      <button onClick={() => navigate(-1)}>Back</button>
      <button onClick={() => navigate(1)}>Forward</button>
    </>
  );
}

describe("KeysPage", () => {
  it("keeps consecutive keystrokes and filter changes during navigation", async () => {
    const originalUrl = window.location.href;
    const originalState = window.history.state;
    window.history.replaceState(null, "", "/keys");
    const { unmount } = render(
      <BrowserRouter>
        <LocationControls />
        <KeysPage />
      </BrowserRouter>,
    );

    const input = screen.getByRole<HTMLInputElement>("textbox", {
      name: "Search Keys",
    });
    const setInputValue = Object.getOwnPropertyDescriptor(
      HTMLInputElement.prototype,
      "value",
    )?.set;

    // Native events let us inspect the input before React commits navigation.
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", false);
    try {
      for (const [character, expected] of [
        ["t", "t"],
        ["o", "to"],
      ]) {
        setInputValue?.call(input, input.value + character);
        input.dispatchEvent(new Event("input", { bubbles: true }));
        expect(input).toHaveValue(expected);
      }
      const scope = screen.getByRole<HTMLSelectElement>("combobox", {
        name: "Filter by Scope",
      });
      scope.value = "pack";
      scope.dispatchEvent(new Event("change", { bubbles: true }));
      expect(input).toHaveValue("to");
      await waitFor(() =>
        expect(screen.getByLabelText("Current URL")).toHaveTextContent(
          "?q=to&owner_type=pack",
        ),
      );
    } finally {
      vi.unstubAllGlobals();
      unmount();
      window.history.replaceState(originalState, "", originalUrl);
    }
  });

  it("uses bookmarked filters and restores them with history navigation", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter
        initialEntries={[
          "/keys?q=token&owner_type=pack&page=3&context=keep#keys",
        ]}
      >
        <LocationControls />
        <KeysPage />
      </MemoryRouter>,
    );

    expect(screen.getByLabelText("Search Keys")).toHaveValue("token");
    const scope = screen.getByLabelText("Filter by Scope");
    expect(scope).toHaveValue("pack");

    await user.selectOptions(scope, "system");
    const url = screen.getByLabelText("Current URL");
    expect(url).toHaveTextContent(
      "?q=token&owner_type=system&context=keep#keys",
    );

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(scope).toHaveValue("pack");
    expect(url).toHaveTextContent(
      "?q=token&owner_type=pack&page=3&context=keep#keys",
    );

    await user.click(screen.getByRole("button", { name: "Forward" }));
    expect(scope).toHaveValue("system");
    await user.clear(screen.getByLabelText("Search Keys"));
    expect(url).toHaveTextContent("?owner_type=system&context=keep#keys");
  });

  it("presents scope and owner ref in one column", () => {
    render(
      <MemoryRouter>
        <KeysPage />
      </MemoryRouter>,
    );

    expect(
      screen.getByRole("columnheader", { name: "Owner" }),
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("columnheader", { name: "Scope" }),
    ).not.toBeInTheDocument();
    const ownerCell = screen.getByRole("cell", { name: "Packcore" });
    expect(within(ownerCell).getByText("Pack")).toBeInTheDocument();
    expect(within(ownerCell).getByText("core")).toBeInTheDocument();
  });

  it("copies the canonical reference", async () => {
    const user = userEvent.setup();
    const writeText = vi.spyOn(navigator.clipboard, "writeText");
    render(
      <MemoryRouter>
        <KeysPage />
      </MemoryRouter>,
    );

    await user.click(
      screen.getByRole("button", {
        name: "Copy reference: pack.core.api_token",
      }),
    );

    expect(writeText).toHaveBeenCalledWith("pack.core.api_token");
    expect(
      screen.getByRole("button", {
        name: "Reference copied: pack.core.api_token",
      }),
    ).toBeInTheDocument();
  });
});
