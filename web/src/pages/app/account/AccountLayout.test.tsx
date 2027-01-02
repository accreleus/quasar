import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { AccountLayout } from "./AccountLayout";
import { AuthContext, type AuthContextValue } from "../../../auth/context";
import { OverlayPreferencesProvider } from "../../../settings/OverlayPreferencesContext";
import { ThemeProvider } from "../../../settings/ThemeContext";

vi.mock("../../../api/me", () => ({
  getUIPreferences: vi.fn().mockRejectedValue(new Error("offline")),
  patchUIPreferences: vi.fn().mockResolvedValue({}),
}));
vi.mock("../libraryCatalog", () => ({
  LibraryCatalogProvider: ({ children }: { children: React.ReactNode }) => children,
  useLibraryCatalog: () => ({ apps: [] }),
  useOptionalLibraryCatalog: () => null,
}));
vi.mock("./onepage/OneSettingsPage", () => ({ OneSettingsPage: () => <p>one page</p> }));

const auth: AuthContextValue = {
  status: "authenticated",
  user: { id: "u1", email: "a@b.io", username: "sam", role: "user" } as AuthContextValue["user"],
  token: "t",
  isAdmin: false,
  sessionExpired: false,
  login: vi.fn(),
  claim: vi.fn(),
  logout: vi.fn(),
};

function renderLayout() {
  return render(
    <MemoryRouter initialEntries={["/app/account/profile"]}>
      <AuthContext.Provider value={auth}>
        <OverlayPreferencesProvider>
          <ThemeProvider>
            <Routes>
              <Route path="/app/account" element={<AccountLayout />}>
                <Route path="profile" element={<p>child route</p>} />
              </Route>
            </Routes>
          </ThemeProvider>
        </OverlayPreferencesProvider>
      </AuthContext.Provider>
    </MemoryRouter>,
  );
}

describe("AccountLayout", () => {
  it("renders the one page, with a rail row per section", () => {
    renderLayout();
    expect(screen.getByText("one page")).toBeInTheDocument();
    expect(screen.queryByText("child route")).toBeNull();
    expect(screen.getByRole("link", { name: "Devices" })).toHaveAttribute("href", "/app/account/devices");
  });
});
