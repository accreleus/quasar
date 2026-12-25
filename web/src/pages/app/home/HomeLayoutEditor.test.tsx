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

async function renderEditor() {
  render(
    <AuthContext.Provider value={{ status: "authenticated", token: "tok" } as unknown as AuthContextValue}>
      <ToastProvider>
        <HomeLayoutEditor scope="/me/home" />
      </ToastProvider>
    </AuthContext.Provider>,
  );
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
});
