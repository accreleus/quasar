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

function mountEditor(scope: homeApi.HomeScope = "/me/home") {
  return render(
    <AuthContext.Provider value={{ status: "authenticated", token: "tok" } as unknown as AuthContextValue}>
      <ToastProvider>
        <HomeLayoutEditor scope={scope} />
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
    expect(screen.getByText(/^Not supported here, removed when you save, and cannot be added back here: Weekend$/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Move Highlights up" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([stored[2], stored[0]]);
    expect(screen.queryByText(/removed when you save/)).not.toBeInTheDocument();
  });

  it("keeps a known kind that carries params, clears them on save, and says so (#1851)", async () => {
    const stored = [
      { id: "fav", kind: "favourites", title: "My picks", enabled: false, params: { limit: 5 } },
      { id: "hl", kind: "highlights", title: "Highlights", enabled: true, params: {} },
    ];
    api.getHomeLayout.mockResolvedValue({ source: "user", sections: stored });
    // parseHomeLayout (control-plane/internal/crud/home_layout.go) refuses any params.
    api.putHomeLayout.mockImplementation(async (_t, _s, sections) => {
      const i = sections.findIndex((s) => Object.keys(s.params ?? {}).length > 0);
      if (i >= 0) throw new Error(`sections[${i}].params: kind "${sections[i].kind}" takes no parameters`);
      return { source: "user", sections };
    });
    await renderEditor();
    expect(screen.getByLabelText("Favourites title")).toHaveValue("My picks");
    expect(screen.getByText("Extra settings not supported here, and cleared when you save: My picks")).toBeInTheDocument();
    expect(screen.queryByText(/removed when you save/)).not.toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("Favourites title"), { target: { value: "Mine" } });
    expect(screen.getByText("Extra settings not supported here, and cleared when you save: My picks")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Move Highlights up" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([stored[1], { ...stored[0], title: "Mine", params: {} }]);
    expect(screen.queryByText(/cleared when you save/)).not.toBeInTheDocument();
  });

  it("can save away a layout whose sections are all unsupported (#1851)", async () => {
    api.getHomeLayout.mockResolvedValue({
      source: "user",
      sections: [{ id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} }],
    });
    mountEditor();
    expect(await screen.findByText(/^Not supported here, removed when you save, and cannot be added back here: Weekend$/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("Home layout saved")).toBeInTheDocument();
    expect(api.putHomeLayout.mock.calls[0][2]).toEqual([]);
    expect(screen.queryByText(/removed when you save/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(screen.getByText("This layout has no sections, so Home shows only the library.")).toBeInTheDocument();
  });

  it.each([
    ["/me/home", "admin"],
    ["/me/home", "builtin"],
    ["/admin/home", "builtin"],
  ] as const)("%s on the %s layout: an unsupported section alone does not enable Save (#1860)", async (scope, source) => {
    api.getHomeLayout.mockResolvedValue({
      source,
      sections: [
        { id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} },
        { id: "hl", kind: "highlights", title: "Highlights", enabled: true, params: {} },
      ],
    });
    mountEditor(scope);
    const title = await screen.findByLabelText("Highlights title");
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    fireEvent.change(title, { target: { value: "Top" } });
    expect(screen.getByRole("button", { name: "Save" })).toBeEnabled();
  });

  it("does not talk about saving when an admin layout has no section to change (#1860)", async () => {
    api.getHomeLayout.mockResolvedValue({
      source: "admin",
      sections: [{ id: "cw", kind: "continue_watching", title: "Weekend", enabled: true, params: {} }],
    });
    mountEditor();
    expect(await screen.findByText("Not supported here: Weekend")).toBeInTheDocument();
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
    expect(await screen.findByText(/^Not supported here, removed when you save, and cannot be added back here: Weekend$/)).toBe(region);
  });
});
