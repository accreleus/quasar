import { fireEvent, render, screen } from "@testing-library/react";
import { Suspense } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { preloadable } from "../lib/preloadable";
import { RouteErrorBoundary, RouteSkeleton } from "./RouteBoundary";

function Broken({ fail }: { fail: boolean }) {
  if (fail) throw new Error("chunk exploded");
  return <p>Recovered route</p>;
}

afterEach(() => vi.unstubAllGlobals());

describe("RouteBoundary", () => {
  it("renders a stable accessible loading skeleton", () => {
    render(<RouteSkeleton label="Loading hosts" />);
    expect(screen.getByRole("status", { name: "Loading hosts" })).toBeInTheDocument();
  });

  it("shows actionable detail and can retry a render failure", () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    let fail = true;
    const { rerender } = render(
      <RouteErrorBoundary><Broken fail={fail} /></RouteErrorBoundary>,
    );
    expect(screen.getByRole("alert")).toHaveTextContent("This view could not be rendered");
    expect(screen.getByText("chunk exploded")).toBeInTheDocument();
    fail = false;
    rerender(<RouteErrorBoundary><Broken fail={fail} /></RouteErrorBoundary>);
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(screen.getByText("Recovered route")).toBeInTheDocument();
    error.mockRestore();
  });

  it("reloads the page on Try again when a page chunk failed to download", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const reload = vi.fn();
    vi.stubGlobal("location", { reload });
    const Page = preloadable(() => Promise.reject<{ Page: () => null }>(new Error("chunk 404"))).component("Page");
    render(
      <RouteErrorBoundary><Suspense fallback={<RouteSkeleton />}><Page /></Suspense></RouteErrorBoundary>,
    );
    expect(await screen.findByText("chunk 404")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(reload).toHaveBeenCalledTimes(1);
    error.mockRestore();
  });
});
