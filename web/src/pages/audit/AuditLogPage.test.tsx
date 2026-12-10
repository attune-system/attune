import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, useLocation, useNavigate } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";
import AuditLogPage from "./AuditLogPage";

const useAuditEvents = vi.fn().mockReturnValue({});
vi.mock("@/hooks/useAuditEvents", () => ({
  useAuditEvents: (...args: unknown[]) => useAuditEvents(...args),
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

describe("AuditLogPage", () => {
  it("applies and clears URL filters while preserving list options", async () => {
    const user = userEvent.setup();
    render(
      <MemoryRouter
        initialEntries={[
          "/audit-log?category=auth&page=3&per_page=25&include_total=true&context=keep&http_method=HEAD",
        ]}
      >
        <LocationControls />
        <AuditLogPage />
      </MemoryRouter>,
    );

    const category = screen.getByLabelText("Category");
    expect(category).toHaveValue("auth");
    expect(screen.getByLabelText("HTTP method")).toHaveValue("HEAD");
    expect(useAuditEvents).toHaveBeenLastCalledWith(
      expect.objectContaining({
        category: "auth",
        page: 3,
        perPage: 25,
        includeTotal: true,
        httpMethod: "HEAD",
      }),
    );

    await user.selectOptions(category, "api");
    expect(useAuditEvents).toHaveBeenLastCalledWith(
      expect.objectContaining({ category: "auth", page: 3 }),
    );
    await user.click(screen.getByRole("button", { name: "Apply filters" }));
    expect(screen.getByLabelText("Current query")).toHaveTextContent(
      "?category=api&per_page=25&include_total=true&context=keep&http_method=HEAD",
    );
    expect(useAuditEvents).toHaveBeenLastCalledWith(
      expect.objectContaining({ category: "api", page: 1 }),
    );

    await user.click(screen.getByRole("button", { name: "Back" }));
    expect(category).toHaveValue("auth");
    await user.click(screen.getByRole("button", { name: "clear" }));
    expect(category).toHaveValue("");
    expect(screen.getByLabelText("Current query")).toHaveTextContent(
      "?per_page=25&include_total=true&context=keep",
    );
  });
});
