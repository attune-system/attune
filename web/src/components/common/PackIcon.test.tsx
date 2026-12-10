import { fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import PackIcon from "./PackIcon";

vi.mock("@/api", () => ({
  OpenAPI: { BASE: "https://attune.example" },
}));

const checkStatus = vi.fn<typeof fetch>();
beforeEach(() => {
  checkStatus.mockReset().mockResolvedValue(new Response(null));
  vi.stubGlobal("fetch", checkStatus);
});
afterEach(() => vi.unstubAllGlobals());

describe("PackIcon content containment", () => {
  it("uses the public HTTP response URL so document navigation retains its CSP", () => {
    const { container } = render(<PackIcon packRef=" untrusted_pack " />);
    const image = container.querySelector("img");

    expect(image).toHaveAttribute(
      "src",
      "https://attune.example/api/v1/packs/untrusted_pack/icon",
    );
    // Do not download/repackage an SVG into an app-origin blob document.
    expect(checkStatus).not.toHaveBeenCalled();
  });

  it("keeps the fallback for missing, invalid or undecodable images", () => {
    const { container } = render(<PackIcon packRef="missing" title="Pack" />);
    fireEvent.error(container.querySelector("img")!);

    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("svg")).not.toBeNull();
    expect(container.firstChild).toHaveAttribute("title", "Pack");
  });

  it("loads a different pack after an image failure", () => {
    const { container, rerender } = render(<PackIcon packRef="no_artwork" />);
    fireEvent.error(container.querySelector("img")!);
    rerender(<PackIcon packRef="ordinary" />);

    expect(container.querySelector("img")).toHaveAttribute(
      "src",
      "https://attune.example/api/v1/packs/ordinary/icon",
    );
  });

  it("shares a 404 check across rows and pages and retries after five minutes", async () => {
    vi.useFakeTimers();
    try {
      const status = Promise.resolve(new Response(null, { status: 404 }));
      checkStatus.mockReturnValue(status);
      const events = render(
        <>
          <PackIcon packRef="core" />
          <PackIcon packRef="core" />
        </>,
      );
      events.container
        .querySelectorAll("img")
        .forEach((img) => fireEvent.error(img));
      events.unmount();
      expect(checkStatus).toHaveBeenCalledTimes(1);
      expect(checkStatus).toHaveBeenCalledWith(
        "https://attune.example/api/v1/packs/core/icon",
        { method: "HEAD" },
      );
      await status;

      const enforcements = render(
        <>
          <PackIcon packRef=" core " />
          <PackIcon packRef="core" />
          <PackIcon packRef="another_pack" />
        </>,
      );
      expect(enforcements.container.querySelectorAll("svg")).toHaveLength(2);
      expect(enforcements.container.querySelectorAll("img")).toHaveLength(1);
      expect(enforcements.container.querySelector("img")).toHaveAttribute(
        "src",
        "https://attune.example/api/v1/packs/another_pack/icon",
      );
      enforcements.unmount();

      vi.advanceTimersByTime(5 * 60 * 1000);
      const executions = render(<PackIcon packRef="core" />);
      expect(executions.container.querySelector("img")).toHaveAttribute(
        "src",
        "https://attune.example/api/v1/packs/core/icon",
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it.each([200, 401, 403, 429, 500, "network error"] as const)(
    "allows a fresh load after an image fails and the status check returns %s",
    async (result) => {
      const status =
        typeof result === "number"
          ? Promise.resolve(new Response(null, { status: result }))
          : Promise.reject(new TypeError("Network error"));
      checkStatus.mockReturnValue(status);
      const { container, rerender } = render(<PackIcon packRef="retry_me" />);
      fireEvent.error(container.querySelector("img")!);
      await status.catch(() => {});
      expect(container.querySelector("svg")).not.toBeNull();

      rerender(<PackIcon packRef="ordinary" />);
      rerender(<PackIcon packRef="retry_me" />);
      expect(container.querySelector("img")).toHaveAttribute(
        "src",
        "https://attune.example/api/v1/packs/retry_me/icon",
      );
      fireEvent.error(container.querySelector("img")!);
      expect(checkStatus).toHaveBeenCalledTimes(2);
    },
  );

  it.each([undefined, null, "", "   "])(
    "shows the fallback when the pack reference is %s",
    (packRef) => {
      const { container } = render(<PackIcon packRef={packRef} />);
      expect(container.querySelector("img")).toBeNull();
      expect(container.querySelector("svg")).not.toBeNull();
    },
  );

  it("encodes the pack reference within the HTTP path", () => {
    const { container } = render(<PackIcon packRef="bad/ref?#" />);
    expect(container.querySelector("img")).toHaveAttribute(
      "src",
      "https://attune.example/api/v1/packs/bad%2Fref%3F%23/icon",
    );
  });
});
