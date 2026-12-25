import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { HomeLayoutEditor } from "./HomeLayoutEditor";
import { BUILTIN_HOME } from "./homeLayout";
import { AuthContext, type AuthContextValue } from "../../../auth/context";
import { ToastProvider } from "../../../components/Toast";
import * as homeApi from "../../../api/home";

vi.mock("../../../api/home");
const api = vi.mocked(homeApi);

beforeEach(() => {
  vi.resetAllMocks();
  api.getHomeLayout.mockResolvedValue(BUILTIN_HOME);
  api.putHomeLayout.mockImplementation(async (_t, _s, sections) => ({ source: "user", sections }));
});

function mountEditor() {
  return render(
    <AuthContext.Provider value={{ status: "authenticated", token: "tok" } as unknown as AuthContextValue}>
      <ToastProvider>
        <HomeLayoutEditor scope="/me/home" />
      </ToastProvider>
    </AuthContext.Provider>,
  );
}

async function renderEditor() {
  mountEditor();
  return (await screen.findByLabelText("Highlights title")) as HTMLInputElement;
}

describe("HomeLayoutEditor", () => {
  it("allows 64 characters as the server counts them, an emoji being one", async () => {
    const title = await renderEditor();
    const save = screen.getByRole("button", { name: "Save" });
    expect(title.maxLength).toBe(-1); // it counts UTF-16 units, and a change event skips it
    fireEvent.change(title, { target: { value: "🎮".repeat(65) } });
    expect(title.value).toBe("🎮".repeat(65)); // never cut under the caret
    expect(title).toHaveAttribute("aria-invalid", "true");
    expect(save).toBeDisabled();
    fireEvent.change(title, { target: { value: "🎮".repeat(64) } });
    expect(title).toHaveAttribute("aria-invalid", "false");
    fireEvent.click(save);
    await waitFor(() => expect(api.putHomeLayout).toHaveBeenCalled());
    expect(api.putHomeLayout.mock.calls[0][2][0].title).toBe("🎮".repeat(64));
  });

  it("moves a row, and not past the ends", async () => {
    await renderEditor();
    expect(screen.getByRole("button", { name: "Move Highlights up" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Move Favourites down" })).toBeDisabled();
    fireEvent.click(screen.getByRole("button", { name: "Move Highlights down" }));
    expect(screen.getAllByRole("textbox").map((t) => t.getAttribute("aria-label"))).toEqual([
      "Jump back in title",
      "Highlights title",
      "Favourites title",
    ]);
  });

  it("saves a stored layout that holds a kind the server refuses, without that section, and says so", async () => {
    const stored = [
      { id: "fav", kind: "favourites", title: "My picks", enabled: false, params: {} },
      { id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} },
      { id: "hl", kind: "highlights", title: "Highlights", enabled: true, params: {} },
    ];
    api.getHomeLayout.mockResolvedValue({ source: "user", sections: stored });
    // parseHomeLayout (control-plane/internal/crud/home_layout.go) refuses the whole body.
    api.putHomeLayout.mockImplementation(async (_t, _s, sections) => {
      const i = sections.findIndex((s) => s.kind === "continue_watching");
      if (i >= 0) throw new Error(`sections[${i}].kind "continue_watching" is not a known kind`);
      return { source: "user", sections };
    });
    await renderEditor();
    expect(screen.getByText(/removed when you save: Weekend$/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Move Highlights up" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([stored[2], stored[0]]);
    expect(screen.queryByText(/removed when you save/)).not.toBeInTheDocument();
  });

  it("treats a known kind with params the server refuses like an unknown kind (#1851)", async () => {
    const stored = [
      { id: "fav", kind: "favourites", title: "My picks", enabled: true, params: { limit: 5 } },
      { id: "hl", kind: "highlights", title: "Highlights", enabled: true, params: {} },
    ];
    api.getHomeLayout.mockResolvedValue({ source: "user", sections: stored });
    await renderEditor();
    expect(screen.getByText(/removed when you save: My picks$/)).toBeInTheDocument();
    expect(screen.queryByLabelText("Favourites title")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([stored[1]]);
  });

  it("can save away a layout whose sections are all unsupported (#1851)", async () => {
    api.getHomeLayout.mockResolvedValue({
      source: "user",
      sections: [{ id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} }],
    });
    mountEditor();
    expect(await screen.findByText(/removed when you save: Weekend$/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([]);
    expect(screen.queryByText(/removed when you save/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
  });

  it("announces the notice: its live region is there before the text (#1851)", async () => {
    api.getHomeLayout.mockResolvedValue({
      source: "user",
      sections: [{ id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} }],
    });
    const { container } = mountEditor();
    const region = container.querySelector("p.hint[aria-live='polite']");
    expect(region).toBeEmptyDOMElement();
    expect(await screen.findByText(/removed when you save: Weekend$/)).toBe(region);
  });
});
