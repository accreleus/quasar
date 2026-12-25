// A described group: its controls come from the descriptor, its values from PATCH /v1/me/region-input.

import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { AuthContext, type AuthContextValue } from "../../../../auth/context";
import { DescribedFields, describedGroups } from "./DescribedSettings";

const api = vi.hoisted(() => ({ getRegionInput: vi.fn(), patchRegionInput: vi.fn() }));
vi.mock("../../../../api/me", () => api);

const auth = {
  status: "authenticated",
  user: { id: "u1", email: "sam@example.io", username: "sam", role: "user" },
  token: "t0k3n",
  isAdmin: false,
  sessionExpired: false,
  login: vi.fn(),
  claim: vi.fn(),
  logout: vi.fn(),
} as unknown as AuthContextValue;

type Fields = Parameters<typeof DescribedFields>[0]["fields"];
const field = (id: string, kind: string, label: string, over: Record<string, unknown> = {}) =>
  ({ id, resource: "region_input", kind, label, ...over }) as unknown as Fields[number];

const body = (region: Record<string, unknown> = {}, input: Record<string, unknown> = {}) => ({
  region: { timezone: null, language: null, region_format: null, ...region },
  input: { keyboard: null, match_cursor: null, mouse_sensitivity: null, raw_mouse: null, flip_scroll: null, nintendo_layout: null, ...input },
  defaults: {
    region: { timezone: "UTC", language: "en-US", region_format: null },
    input: { keyboard: { layout: "us", variant: "" }, match_cursor: "auto", mouse_sensitivity: 1, raw_mouse: false, flip_scroll: false, nintendo_layout: false },
  },
});

const renderFields = (fields: Fields) =>
  render(
    <AuthContext.Provider value={auth}>
      <DescribedFields fields={fields} />
    </AuthContext.Provider>,
  );

beforeEach(() => {
  vi.clearAllMocks();
  api.getRegionInput.mockResolvedValue(body());
  api.patchRegionInput.mockResolvedValue(body());
});

describe("described settings", () => {
  it("keeps the built-in screens until the descriptor names a resource this client knows", () => {
    expect(describedGroups(undefined)).toBeNull();
    expect(describedGroups({ revision: "r", groups: [] })).toBeNull();
    const later = field("a", "toggle", "A", { resource: "later" });
    expect(describedGroups({ revision: "r", groups: [{ id: "g", title: "G", fields: [later] }] })).toBeNull();
  });

  it("skips a kind, resource or id it does not know", async () => {
    renderFields([
      field("input.flip_scroll", "toggle", "Reverse the wheel"),
      field("input.raw_mouse", "colour", "Unknown kind"),
      field("input.later", "toggle", "Unknown id"),
      field("constructor", "toggle", "Prototype id"),
      field("input.nintendo_layout", "toggle", "Unknown resource", { resource: "later" }),
    ]);
    expect(await screen.findByText("Reverse the wheel")).toBeTruthy();
    expect(screen.queryByText(/Unknown|Prototype/)).toBeNull();
  });

  it("offers the served timezones and keeps a saved zone that is not among them", async () => {
    api.getRegionInput.mockResolvedValue(body({ timezone: "Asia/Calcutta" }));
    renderFields([
      field("region.timezone", "timezone", "Time zone", {
        options: [{ value: "Europe/London", label: "Europe/London" }, { value: "Asia/Tokyo", label: "Asia/Tokyo" }],
      }),
    ]);
    const list = await screen.findByRole("listbox");
    expect(within(list).getAllByRole("option")).toHaveLength(4); // follow, two served, the saved one
    expect(within(list).getByRole("option", { name: /Calcutta/ }).getAttribute("aria-selected")).toBe("true");
    expect(api.patchRegionInput).not.toHaveBeenCalled();
    fireEvent.click(within(list).getByRole("option", { name: /Tokyo/ }));
    await waitFor(() => expect(api.patchRegionInput).toHaveBeenCalledWith("t0k3n", { region: { timezone: "Asia/Tokyo" } }));
  });

  it("keeps a saved value outside the served options and writes only the field that changed", async () => {
    api.getRegionInput.mockResolvedValue(body({ language: "cy-GB" }));
    renderFields([
      field("region.language", "choice", "Language", { options: [{ value: "de-DE", label: "Deutsch" }] }),
      field("region.region_format", "choice", "Region format", { constraints: { pattern: "^[a-z]{2,3}-[A-Z]{2}$" } }),
    ]);
    const language = (await screen.findByLabelText("Language")) as HTMLSelectElement;
    expect(language.value).toBe("cy-GB");
    fireEvent.change(screen.getByLabelText("Region format"), { target: { value: "en-AU" } });
    await waitFor(() => expect(api.patchRegionInput).toHaveBeenCalledWith("t0k3n", { region: { region_format: "en-AU" } }));
    expect(api.patchRegionInput).toHaveBeenCalledTimes(1);
  });

  it("checks free text against its pattern and shows the route's refusal", async () => {
    const { ApiError } = await import("../../../../api/client");
    api.patchRegionInput.mockRejectedValue(new ApiError(400, "validation_failed", "region.language: no"));
    renderFields([field("region.language", "text", "Language", { constraints: { pattern: "^[a-z]{2}-[A-Z]{2}$", max_length: 5 } })]);
    const box = await screen.findByLabelText("Language");
    fireEvent.change(box, { target: { value: "nope" } });
    fireEvent.blur(box);
    expect(screen.getByRole("status").textContent).toBe("Language is not an accepted value.");
    expect(api.patchRegionInput).not.toHaveBeenCalled();
    fireEvent.change(box, { target: { value: "cy-GB" } });
    fireEvent.blur(box);
    await waitFor(() => expect(screen.getByRole("status").textContent).toBe("region.language: no"));
  });

  it("takes the served choices and bounds, and never writes a read-only field", async () => {
    renderFields([
      field("input.match_cursor", "choice", "Cursor", { options: [{ value: "auto", label: "Automatic" }, { value: "off", label: "Never" }] }),
      field("input.mouse_sensitivity", "number", "Speed", { constraints: { min: 0.5, max: 2 } }),
      field("input.flip_scroll", "toggle", "Reverse the wheel", { read_only: true }),
    ]);
    expect(await screen.findByText("Never")).toBeTruthy();
    expect(screen.getByLabelText("Speed").getAttribute("min")).toBe("-1");
    expect(screen.getByLabelText("Speed").getAttribute("max")).toBe("1");
    const wheel = screen.getByRole("checkbox", { name: "Reverse the wheel" });
    expect((wheel as HTMLInputElement).disabled).toBe(true);
    fireEvent.click(screen.getByText("Never"));
    await waitFor(() => expect(api.patchRegionInput).toHaveBeenCalledWith("t0k3n", { input: { match_cursor: "off" } }));
  });
});
