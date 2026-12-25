import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../../../auth/context", () => ({ useAuth: () => ({ token: "admin-token" }) }));
const toast = vi.hoisted(() => ({ addToast: vi.fn() }));
vi.mock("../../../../components/Toast", () => ({ useToast: () => ({ addToast: toast.addToast, removeToast: vi.fn() }) }));
vi.mock("../../../../api/admin", () => ({
  getHostPolicy: vi.fn(), getHostIdleApply: vi.fn(),
  approveHostIdleApply: vi.fn(), cancelHostIdleApply: vi.fn(), releaseHostRecoveryHold: vi.fn(),
}));

import * as api from "../../../../api/admin";
import { ApiError } from "../../../../api/client";
import { IdleApplyPolicy } from "./IdleApplyPolicy";

const preview = {
  available: true, revision: "1", content_sha256: "a".repeat(64), resolved: { encoder: "openh264" },
  prerequisites_sha256: "b".repeat(64), prerequisites: [{ kind: "last_verified_group_digest", id: "c".repeat(64) }],
  approval_boot_incarnation: "00000000-0000-4000-8000-000000000001",
  approval_review_id: "00000000-0000-4000-8000-000000000002", remedy: null,
};
const view = (attemptId: string | null = null) => ({
  revision: "1", choices: { encoder: { source: "explicit", value: "openh264" } }, resolved: {},
  groups: { hardware: { desired_revision: "1", applied_revision: null, desired_digest: "a".repeat(64), scope: "restart", status: "pending", fresh: false, remedy: null, attempt_id: attemptId, approval_preview: preview } },
  image_preparation: { status: "unknown", observed_at: null, remedy: null },
  readiness: { status: "unknown", observed_at: null, remedy: null },
});
const waiting = { attempt_id: "00000000-0000-4000-8000-000000000003", group: "hardware", revision: "1", content_sha256: preview.content_sha256,
  prerequisites_sha256: preview.prerequisites_sha256, phase: "waiting", started: false, admission_restricted: true, remedy: "Waiting for sessions.", next_retry_at: null };

describe("idle apply policy", () => {
  beforeEach(() => { vi.clearAllMocks(); vi.mocked(api.getHostPolicy).mockResolvedValue(view() as never); });

  const uncertain = { ...waiting, phase: "uncertain", started: true, remedy: null, recovery_release: null };
  const pending = (waiting_for: string) => ({ ...uncertain, recovery_release: { state: "pending", requested_at: "2026-10-30T12:00:00Z", waiting_for } });

  it("requests a release only after the operator acknowledges the host is unverified, and keeps the hold", async () => {
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(uncertain as never);
    vi.mocked(api.releaseHostRecoveryHold).mockResolvedValue(pending("agent_report") as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    fireEvent.click(await screen.findByRole("button", { name: "Release recovery hold" }));
    expect(screen.getByText(/state is unverified/)).toBeTruthy();
    const confirm = screen.getByRole("button", { name: "Release hold" }) as HTMLButtonElement;
    expect(confirm.disabled).toBe(true);
    fireEvent.click(screen.getByRole("checkbox", { name: /configuration is unverified/ }));
    vi.mocked(api.getHostIdleApply).mockResolvedValue(pending("agent_report") as never);
    fireEvent.click(confirm);
    await waitFor(() => expect(api.releaseHostRecoveryHold).toHaveBeenCalledWith("admin-token", "host-1", waiting.attempt_id));
    expect(await screen.findByText(/Release requested\. Waiting for the agent to confirm/)).toBeTruthy();
    expect(screen.getByText(/Admission remains protected/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Release recovery hold" })).toBeNull();
  });

  it("says what a pending release waits for", async () => {
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(pending("agent_upgrade") as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/update the agent/)).toBeTruthy();
  });

  it("shows a released attempt as released, with no action", async () => {
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue({ ...uncertain, phase: "released", admission_restricted: false,
      recovery_release: { state: "released", requested_at: "2026-10-30T12:00:00Z", waiting_for: null } } as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/An administrator released the recovery hold/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Release recovery hold" })).toBeNull();
    expect(screen.queryByText(/Admission remains protected/)).toBeNull();
  });

  it("an uncertain attempt that holds nothing offers no release and claims none", async () => {
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue({ ...uncertain, admission_restricted: false } as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Approval: uncertain/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Release recovery hold" })).toBeNull();
    expect(screen.queryByText(/An administrator released/)).toBeNull();
  });

  it("offers an applied attempt's recovery hold and says the control plane ends it", async () => {
    const applied = { ...uncertain, phase: "applied", started: true, admission_restricted: true, recovery_release: null };
    const releasedNow = { ...applied, admission_restricted: false,
      recovery_release: { state: "released", requested_at: "2026-10-30T12:00:00Z", waiting_for: null } };
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(applied as never);
    vi.mocked(api.releaseHostRecoveryHold).mockResolvedValue(releasedNow as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Admission remains protected/)).toBeTruthy();
    fireEvent.click(await screen.findByRole("button", { name: "Release recovery hold" }));
    expect(screen.getByText(/without asking the host's agent/)).toBeTruthy();
    fireEvent.click(screen.getByRole("checkbox", { name: /configuration is unverified/ }));
    vi.mocked(api.getHostIdleApply).mockResolvedValue(releasedNow as never);
    fireEvent.click(screen.getByRole("button", { name: "Release hold" }));
    await waitFor(() => expect(api.releaseHostRecoveryHold).toHaveBeenCalledWith("admin-token", "host-1", waiting.attempt_id));
    await waitFor(() => expect(toast.addToast).toHaveBeenCalledWith({
      variant: "success", title: "Recovery hold released. The host takes new sessions again, unless another hold remains." }));
    expect(await screen.findByText(/The attempt stays applied and its group is unchanged/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Release recovery hold" })).toBeNull();
  });

  it("releases the attempt the dialog opened on, even if a refresh swaps the attempt", async () => {
    const other = { ...uncertain, attempt_id: "00000000-0000-4000-8000-000000000009" };
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(uncertain as never);
    vi.mocked(api.releaseHostRecoveryHold).mockResolvedValue(pending("agent_report") as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    fireEvent.click(await screen.findByRole("button", { name: "Release recovery hold" }));
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(other.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(other as never);
    fireEvent.click(screen.getByRole("button", { name: "Refresh status" }));
    await waitFor(() => expect(api.getHostIdleApply).toHaveBeenLastCalledWith("admin-token", "host-1", other.attempt_id));
    fireEvent.click(screen.getByRole("checkbox", { name: /configuration is unverified/ }));
    fireEvent.click(screen.getByRole("button", { name: "Release hold" }));
    await waitFor(() => expect(api.releaseHostRecoveryHold).toHaveBeenCalledWith("admin-token", "host-1", waiting.attempt_id));
  });

  it("shows an unavailable candidate through the group remedy without inventing review fields", async () => {
    const missing = view();
    missing.groups.hardware.approval_preview = null as never;
    missing.groups.hardware.remedy = "Current authenticated inventory is unavailable." as never;
    vi.mocked(api.getHostPolicy).mockResolvedValue(missing as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText("Current authenticated inventory is unavailable.")).toBeTruthy();
    expect((screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement).disabled).toBe(true);
  });

  it("shows the group remedy beside an available candidate", async () => {
    const reoffered = view();
    reoffered.groups.hardware.remedy = "The applied configuration stays until you approve." as never;
    vi.mocked(api.getHostPolicy).mockResolvedValue(reoffered as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText("The applied configuration stays until you approve.")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Review this configuration" })).toBeTruthy();
  });

  it("approves the reviewed tuple and shows waiting without claiming application", async () => {
    vi.mocked(api.approveHostIdleApply).mockResolvedValue(waiting as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Approval never ends a running session/)).toBeTruthy();
    expect(screen.getByText("openh264")).toBeTruthy();
    expect(screen.getByText("explicit")).toBeTruthy();
    expect(screen.getByText("last_verified_group_digest")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Review this configuration" }));
    fireEvent.click(screen.getByRole("button", { name: "Approve idle apply" }));
    await waitFor(() => expect(api.approveHostIdleApply).toHaveBeenCalledWith(
      "admin-token", "host-1", "hardware", preview, expect.any(String),
    ));
    expect(await screen.findByText(/Approval: waiting/)).toBeTruthy();
    expect(screen.getByText(/Saved configuration: pending/)).toBeTruthy();
    expect(screen.queryByText(/applied successfully/i)).toBeNull();
  });

  it("reloads an existing attempt and cancels without removing saved policy", async () => {
    vi.mocked(api.getHostPolicy).mockResolvedValue(view(waiting.attempt_id) as never);
    vi.mocked(api.getHostIdleApply).mockResolvedValue(waiting as never);
    vi.mocked(api.cancelHostIdleApply).mockResolvedValue({ ...waiting, phase: "revoked_unstarted", admission_restricted: false } as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Approval: waiting/)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Cancel approval" }));
    await waitFor(() => expect(api.cancelHostIdleApply).toHaveBeenCalledWith("admin-token", "host-1", waiting.attempt_id));
    expect(await screen.findByText(/Approval: revoked unstarted/)).toBeTruthy();
    expect(screen.getByText(/Saved configuration: pending/)).toBeTruthy();
  });

  it("requires a fresh review when a status refresh changes the approval facts", async () => {
    const changed = view();
    changed.groups.hardware.approval_preview = {
      ...preview, approval_review_id: "00000000-0000-4000-8000-000000000004",
      resolved: { encoder: "nvenc" },
    };
    vi.mocked(api.getHostPolicy).mockResolvedValueOnce(view() as never).mockResolvedValue(changed as never);
    vi.mocked(api.approveHostIdleApply).mockResolvedValue(waiting as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    fireEvent.click(await screen.findByRole("button", { name: "Review this configuration" }));
    expect(screen.getByText("openh264")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Refresh status" }));
    expect(await screen.findByRole("alert")).toHaveProperty("textContent", expect.stringContaining("reviewed configuration changed"));
    expect((screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement).disabled).toBe(true);
    expect(api.approveHostIdleApply).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Review current configuration" }));
    expect(screen.getByText("nvenc")).toBeTruthy();
    expect(screen.queryByText("openh264")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Approve idle apply" }));
    await waitFor(() => expect(api.approveHostIdleApply).toHaveBeenCalledWith(
      "admin-token", "host-1", "hardware", changed.groups.hardware.approval_preview, expect.any(String),
    ));
  });

  it("keeps a rejected review blocked until the operator reviews refreshed facts", async () => {
    vi.mocked(api.approveHostIdleApply).mockRejectedValue(new ApiError(409, "approval_superseded", "Review changed"));
    render(<IdleApplyPolicy hostId="host-1" />);
    fireEvent.click(await screen.findByRole("button", { name: "Review this configuration" }));
    fireEvent.click(screen.getByRole("button", { name: "Approve idle apply" }));
    expect(await screen.findByText(/This review was superseded/)).toBeTruthy();
    expect((screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement).disabled).toBe(true);
    expect(api.approveHostIdleApply).toHaveBeenCalledTimes(1);
  });

  it("does not let an older status read overwrite a granted approval", async () => {
    let finishOldRead!: (value: ReturnType<typeof view>) => void;
    const oldRead = new Promise<ReturnType<typeof view>>((resolve) => { finishOldRead = resolve; });
    vi.mocked(api.getHostPolicy).mockResolvedValueOnce(view() as never).mockReturnValueOnce(oldRead as never);
    vi.mocked(api.approveHostIdleApply).mockResolvedValue(waiting as never);
    render(<IdleApplyPolicy hostId="host-1" />);
    fireEvent.click(await screen.findByRole("button", { name: "Review this configuration" }));
    fireEvent.click(screen.getByRole("button", { name: "Refresh status" }));
    await waitFor(() => expect(api.getHostPolicy).toHaveBeenCalledTimes(2));
    fireEvent.click(screen.getByRole("button", { name: "Approve idle apply" }));
    expect(await screen.findByText(/Approval: waiting/)).toBeTruthy();
    finishOldRead(view());
    await waitFor(() => expect(screen.getByText(/Approval: waiting/)).toBeTruthy());
  });

  it("renders review warnings beside approve with the GPU name and index, and keeps approve enabled", async () => {
    const warnedPreview = {
      ...preview,
      resolved: { encoder: "vulkan", render_node: "/dev/dri/by-path/pci-0000:01:00.0-render" },
      warnings: [{
        code: "vulkan_encode_excluded",
        message: "GPU 0 will be used for Vulkan encode, and its driver excludes Vulkan encode. Use nvenc or Automatic instead.",
        gpu_index: 0,
        recommended: "nvenc" as const,
      }],
    };
    const warnedView = {
      ...view(),
      choices: { encoder: { source: "explicit", value: "vulkan" } },
      groups: { hardware: { ...view().groups.hardware, approval_preview: warnedPreview } },
    };
    vi.mocked(api.getHostPolicy).mockResolvedValue(warnedView as never);
    vi.mocked(api.approveHostIdleApply).mockResolvedValue(waiting as never);
    const gpus = [{ gpu_index: 0, vendor: "nvidia", model: "NVIDIA GeForce RTX 5090" }];
    render(<IdleApplyPolicy hostId="host-1" gpus={gpus as never} />);

    const label = await screen.findByText(/GPU 0 \(GeForce RTX 5090\)/);
    const notice = label.closest(".note.warn");
    expect(notice).not.toBeNull();
    expect(notice?.textContent).toContain("Use nvenc or Automatic instead.");

    fireEvent.click(screen.getByRole("button", { name: "Review this configuration" }));
    const approve = screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement;
    expect(approve.disabled).toBe(false);
    fireEvent.click(approve);
    await waitFor(() => expect(api.approveHostIdleApply).toHaveBeenCalledWith(
      "admin-token", "host-1", "hardware", warnedPreview, expect.any(String),
    ));
  });

  it("renders no warning notice when warnings are absent or empty", async () => {
    const { container, unmount } = render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Approval never ends a running session/)).toBeTruthy();
    expect(container.querySelector(".note.warn")).toBeNull();
    unmount();

    const emptyWarningsView = {
      ...view(),
      groups: { hardware: { ...view().groups.hardware, approval_preview: { ...preview, warnings: [] } } },
    };
    vi.mocked(api.getHostPolicy).mockResolvedValue(emptyWarningsView as never);
    const { container: container2 } = render(<IdleApplyPolicy hostId="host-1" />);
    expect(await screen.findByText(/Approval never ends a running session/)).toBeTruthy();
    expect(container2.querySelector(".note.warn")).toBeNull();
  });

  it("renders only message for an unknown warning code and does not stale review when warnings change", async () => {
    const unknownWarningView = {
      ...view(),
      groups: {
        hardware: {
          ...view().groups.hardware,
          approval_preview: {
            ...preview,
            warnings: [{ code: "future_notice", message: "Future server advice.", gpu_index: 0, extra: "ignored" }],
          },
        },
      },
    };
    vi.mocked(api.getHostPolicy)
      .mockResolvedValueOnce(view() as never)
      .mockResolvedValueOnce(unknownWarningView as never);
    render(<IdleApplyPolicy hostId="host-1" gpus={[{ gpu_index: 0, vendor: "nvidia", model: "RTX 5090" }] as never} />);

    fireEvent.click(await screen.findByRole("button", { name: "Review this configuration" }));
    expect((screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement).disabled).toBe(false);

    fireEvent.click(screen.getByRole("button", { name: "Refresh status" }));
    const notice = await screen.findByText("Future server advice.");
    expect(notice.className).toContain("note warn");
    expect(notice.textContent).toBe("Future server advice.");
    expect(screen.queryByRole("alert")).toBeNull();
    expect((screen.getByRole("button", { name: "Approve idle apply" }) as HTMLButtonElement).disabled).toBe(false);
  });
});
