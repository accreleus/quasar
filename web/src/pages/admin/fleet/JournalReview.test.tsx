import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../../../auth/context", () => ({ useAuth: () => ({ token: "admin-token" }) }));
const toast = vi.hoisted(() => ({ addToast: vi.fn() }));
vi.mock("../../../components/Toast", () => ({ useToast: () => ({ addToast: toast.addToast, removeToast: vi.fn() }) }));
vi.mock("../../../api/admin", () => ({ getHostJournalReview: vi.fn(), acceptHostRestoredJournal: vi.fn() }));

import * as api from "../../../api/admin";
import type { Host } from "../../../api/types";
import { AdmissionReasons } from "./AdmissionReasons";

const hostId = "00000000-0000-4000-8000-000000000001";
const host = {
  id: hostId, status: "draining",
  admission_restrictions: [{ owner_kind: "reconciliation", reason: "journal_quarantine", created_at: "2026-12-25T00:00:00Z" }],
} as unknown as Host;
const entry = (phase: string) => ({
  attempt_id: "00000000-0000-4000-8000-000000000002", group: "hardware", revision: "3",
  content_sha256: "c".repeat(64), phase, journal_sequence: "6", reported_at: "2026-12-25T00:00:00Z",
});
const token = "d".repeat(64);

describe("agent journal review", () => {
  beforeEach(() => vi.clearAllMocks());

  it("accepts the listed entries only after the operator says the database was restored", async () => {
    vi.mocked(api.getHostJournalReview).mockResolvedValue({ state: "quarantined", review: token, entries: [entry("applied")] });
    vi.mocked(api.acceptHostRestoredJournal).mockResolvedValue({ state: "pending", review: null, entries: [] });
    render(<AdmissionReasons host={host} />);
    expect(api.getHostJournalReview).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Review entries" }));
    await screen.findByText(/hardware revision 3, applied/);
    const accept = screen.getByRole("button", { name: "Accept as restored history" });
    expect(accept).toBeDisabled();
    fireEvent.click(screen.getByRole("checkbox"));
    fireEvent.click(accept);
    await waitFor(() => expect(api.acceptHostRestoredJournal).toHaveBeenCalledWith("admin-token", hostId, token));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("offers no acceptance while an entry is uncertain", async () => {
    vi.mocked(api.getHostJournalReview).mockResolvedValue({ state: "quarantined", review: null, entries: [entry("uncertain")] });
    render(<AdmissionReasons host={host} />);
    fireEvent.click(screen.getByRole("button", { name: "Review entries" }));
    await screen.findByText(/unfinished or uncertain/);
    expect(screen.queryByRole("checkbox")).toBeNull();
    expect(screen.getByRole("button", { name: "Accept as restored history" })).toBeDisabled();
  });

  it("shows no control on any other hold", () => {
    render(<AdmissionReasons host={{ ...host, admission_restrictions: [{ owner_kind: "reconciliation", reason: "journal_reconciliation", created_at: "2026-12-25T00:00:00Z" }] } as unknown as Host} />);
    expect(screen.queryByRole("button", { name: "Review entries" })).toBeNull();
  });
});
