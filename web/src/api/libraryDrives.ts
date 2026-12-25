// Library drives (control-api.md §Library drives, amendment 116).
//
// CONTRACT UNSIGNED: these types are written by hand to the amendment's draft
// openapi.yaml, because schema.d.ts is generated from the signed pin. Once the
// amendment is signed and the pin moves, replace every type here with
// components["schemas"][…]; the functions stay.

import { apiFetch } from "./client";

export type LibraryDriveSubject =
  | { subject_type: "all"; subject_id: null; subject_username: null }
  | { subject_type: "user"; subject_id: string; subject_username: string };

export type LibraryDriveSubjectWrite =
  | { subject_type: "all" }
  | { subject_type: "user"; subject_id: string };

export interface LibraryDrive {
  id: string;
  name: string;
  app_id: string;
  app_name: string;
  host_id: string;
  host_node_name: string;
  host_path: string;
  container_path: string;
  enabled: boolean;
  /** Also false while the host is not connected. */
  supported: boolean;
  subjects: LibraryDriveSubject[];
  created_at: string;
  updated_at: string;
}

/** A deleted drive whose directory stays reserved until it is released. */
export interface RetiredLibraryDrive {
  id: string;
  name: string;
  host_id: string;
  host_node_name: string;
  host_path: string;
  retired_at: string;
}

export interface LibraryDriveList {
  items: LibraryDrive[];
  retired: RetiredLibraryDrive[];
}

export interface LibraryDriveWrite {
  name: string;
  app_id: string;
  host_id: string;
  host_path: string;
  container_path: string;
  enabled?: boolean;
}

export interface LibraryDrivePatch {
  name?: string;
  enabled?: boolean;
}

export interface LibraryDriveFolder {
  folder: string;
  /** Null only after the account was deleted. */
  user_id: string | null;
  username: string | null;
  created_at: string;
  /** Set when the control plane cannot say whether the directory was made. */
  detached_at: string | null;
}

const BASE = "/admin/library-drives";
const drivePath = (id: string) => `${BASE}/${encodeURIComponent(id)}`;

export function listLibraryDrives(token: string, signal?: AbortSignal): Promise<LibraryDriveList> {
  return apiFetch<LibraryDriveList>(BASE, { token, signal });
}

export function createLibraryDrive(token: string, body: LibraryDriveWrite): Promise<LibraryDrive> {
  return apiFetch<LibraryDrive>(BASE, { method: "POST", body, token });
}

export function updateLibraryDrive(token: string, id: string, body: LibraryDrivePatch): Promise<LibraryDrive> {
  return apiFetch<LibraryDrive>(drivePath(id), { method: "PATCH", body, token });
}

/** Retires the drive: its directory stays reserved until {@link releaseLibraryDrive}. */
export function deleteLibraryDrive(token: string, id: string): Promise<void> {
  return apiFetch<void>(drivePath(id), { method: "DELETE", token });
}

export function releaseLibraryDrive(token: string, id: string): Promise<void> {
  return apiFetch<void>(`${drivePath(id)}/release`, { method: "POST", token });
}

/** Replaces the whole set of subjects. */
export function setLibraryDriveAssignments(
  token: string,
  id: string,
  subjects: LibraryDriveSubjectWrite[],
): Promise<LibraryDrive> {
  return apiFetch<LibraryDrive>(`${drivePath(id)}/assignments`, { method: "PUT", body: { subjects }, token });
}

export function listLibraryDriveFolders(
  token: string,
  id: string,
  signal?: AbortSignal,
): Promise<{ items: LibraryDriveFolder[] }> {
  return apiFetch<{ items: LibraryDriveFolder[] }>(`${drivePath(id)}/folders`, { token, signal });
}
