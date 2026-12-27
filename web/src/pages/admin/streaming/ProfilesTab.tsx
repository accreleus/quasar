// Stream profiles tab (v3 handoff §A.17, mockup pageStreamProfiles()): the
// encode rungs, grouped by codec — one codec per rung, chained by launch
// profiles. Authorization is server-enforced; UX only (invariant #6).

import { useEffect, useRef, useState } from "react";
import * as adminApi from "../../../api/admin";
import type { CatalogCodec, StreamProfile } from "../../../api/types";
import { useAuth } from "../../../auth/context";
import { ActionsMenu, type ActionsMenuItem } from "../../../components/ActionsMenu";
import { Button } from "../../../components/Button";
import { Chip } from "../../../components/Chip";
import { IconPlus } from "../../../components/icons";
import { Modal } from "../../../components/Modal";
import { ResourceStates } from "../../../components/ResourceStates";
import { Table, type TableColumn } from "../../../components/Table";
import { useToast } from "../../../components/Toast";
import { useAdminAction } from "../../../lib/resource/action";
import { useResource } from "../../../lib/resource/react";
import { formatMbps } from "./launchProfileHelpers";
import { CODEC_GROUPS, CODEC_GROUP_LABEL, CODEC_GROUP_NOTE, codecFallbackLabel, deleteDisabledTitle, groupByCodec, isStreamProfileInUse } from "./streamProfileHelpers";
import { StreamProfileDrawer } from "./StreamProfileDrawer";
import { useSectionHead } from "../../../components/shell/sectionHead";

function browserChip(support: StreamProfile["browser_client"]) {
  if (support === "recommended") return <Chip variant="success">Recommended</Chip>;
  if (support === "risky") return <Chip variant="warning">Risky</Chip>;
  return <Chip variant="neutral">Supported</Chip>;
}

function CodecCard({
  codec,
  profiles,
  onEdit,
  onDeleteClick,
}: {
  codec: CatalogCodec;
  profiles: StreamProfile[];
  onEdit: (p: StreamProfile) => void;
  onDeleteClick: (p: StreamProfile) => void;
}) {
  const columns: TableColumn<StreamProfile>[] = [
    { key: "name", header: "Profile", render: (p) => <span className="mono primary">{p.display_name}</span> },
    { key: "res", header: "Resolution", render: (p) => <span className="mono">{p.width}×{p.height}</span> },
    { key: "fps", header: "FPS", align: "right", render: (p) => <span className="mono">{p.fps}</span> },
    {
      key: "br",
      header: "Bitrate",
      align: "right",
      render: (p) => <span className="mono">{formatMbps(p.nominal_bitrate_kbps)} Mb/s</span>,
    },
    {
      key: "floor",
      header: "ABR floor",
      align: "right",
      render: (p) => <span className="mono muted">{formatMbps(p.abr_floor_kbps)} Mb/s</span>,
    },
    {
      key: "enc",
      header: "Encoder",
      render: (p) => (p.hardware_encoder_required ? "Hardware encoder" : "Universal"),
    },
    { key: "browser", header: "Browser", render: (p) => browserChip(p.browser_client) },
    {
      key: "used",
      header: "Used by",
      align: "right",
      render: (p) => {
        const n = p.used_by?.length ?? 0;
        const sessions = p.session_count ?? 0;
        return `${n} profile${n === 1 ? "" : "s"}${sessions > 0 ? ` · ${sessions} active session${sessions === 1 ? "" : "s"}` : ""}`;
      },
    },
    {
      key: "menu",
      header: "",
      render: (p) => {
        const inUse = isStreamProfileInUse(p);
        const items: ActionsMenuItem[] = [
          { key: "edit", label: "Edit", onClick: () => onEdit(p) },
          {
            key: "delete",
            label: "Delete",
            variant: "danger",
            onClick: () => onDeleteClick(p),
            disabled: inUse,
            title: inUse ? deleteDisabledTitle(p.used_by?.length ?? 0, p.session_count ?? 0) : undefined,
          },
        ];
        return <ActionsMenu label={`Actions for ${p.display_name}`} items={items} />;
      },
    },
  ];

  return (
    <div className="card">
      <div className="panel-head">
        <span className="panel-title">{CODEC_GROUP_LABEL[codec]}</span>
        <div className="acts">
          <Chip variant={codec === "h264" ? undefined : "accent"}>{codecFallbackLabel(codec)}</Chip>
          <Chip>{profiles.length} rung{profiles.length === 1 ? "" : "s"}</Chip>
        </div>
      </div>
      <p className="hint mt3 sp-group-note">
        {CODEC_GROUP_NOTE[codec]}
      </p>
      <div className="sp-group-table">
        <Table columns={columns} rows={profiles} rowKey={(p) => p.id} />
      </div>
    </div>
  );
}

const POLL_MS = 5000;
const EMPTY_PROFILES: StreamProfile[] = [];

type EditorTarget =
  | { mode: "new" }
  | { mode: "edit"; id: string; displayName: string }
  | null;

export function ProfilesTab() {
  const { token } = useAuth();
  const { addToast } = useToast();

  const resource = useResource({
    label: "stream profiles",
    pollMs: POLL_MS,
    initialData: [] as StreamProfile[],
    fetch: async (ctx) => (await adminApi.listStreamProfiles(ctx.token)).items,
  });
  const rows = resource.data ?? EMPTY_PROFILES;

  // Discriminated union keeps creating ("new") separate from editing a rung
  // whose literal id is "new", while resolving live row updates on poll.
  const [editorTarget, setEditorTarget] = useState<EditorTarget>(null);
  const [deleteTarget, setDeleteTarget] = useState<StreamProfile | null>(null);
  const selfDeletedIdRef = useRef<string | null>(null);

  const editorProfile =
    editorTarget?.mode === "edit"
      ? rows.find((p) => p.id === editorTarget.id) ?? null
      : null;

  useEffect(() => {
    if (editorTarget?.mode !== "edit" || resource.loading) return;
    if (rows.some((p) => p.id === editorTarget.id)) return;
    setEditorTarget(null);
    if (selfDeletedIdRef.current === editorTarget.id) {
      selfDeletedIdRef.current = null;
      return;
    }
    addToast({
      variant: "info",
      title: `"${editorTarget.displayName}" was deleted`,
      body: "Closed the editor because this stream profile no longer exists.",
    });
  }, [editorTarget, rows, resource.loading, addToast]);

  const del = useAdminAction<[StreamProfile], void>(
    (profile) =>
      resource.mutate(
        (ctx) => adminApi.deleteStreamProfile(ctx.token, profile.id),
        (items) => {
          selfDeletedIdRef.current = profile.id;
          return items.filter((p) => p.id !== profile.id);
        },
      ),
    {
      success: (_result, profile) => `"${profile.display_name}" deleted`,
      failure: "could not delete stream profile",
      onSuccess: (_result, profile) => {
        setDeleteTarget(null);
        if (editorTarget?.mode === "edit" && editorTarget.id === profile.id) setEditorTarget(null);
      },
    },
  );

  const groups = groupByCodec(rows);

  // The head is the Streaming section's (../Streaming.tsx); this tab fills it in.
  useSectionHead({
    sub: "The encode rungs themselves, grouped by codec",
    actions: (
      <Button variant="primary" onClick={() => setEditorTarget({ mode: "new" })}>
        <IconPlus />
        New stream profile
      </Button>
    ),
    counts: { profiles: rows.length },
  });

  return (
    <section className="page">
      <ResourceStates
        loading={resource.loading}
        error={resource.errorMessage}
        isEmpty={rows.length === 0}
        empty="No stream profiles yet. Create one to start building a launch profile."
      />

      {!resource.loading && CODEC_GROUPS.map((codec) => {
        const group = groups.get(codec) ?? [];
        if (group.length === 0) return null;
        return (
          <CodecCard
            key={codec}
            codec={codec}
            profiles={group}
            onEdit={(p) => setEditorTarget({ mode: "edit", id: p.id, displayName: p.display_name })}
            onDeleteClick={(p) => setDeleteTarget(p)}
          />
        );
      })}

      {/* Delete confirmation */}
      {deleteTarget && (
        <Modal
          open
          onClose={() => setDeleteTarget(null)}
          title="Delete stream profile"
          footer={
            <>
              <Button variant="ghost" onClick={() => setDeleteTarget(null)}>Cancel</Button>
              <Button variant="danger" disabled={del.pending != null} onClick={() => void del.run(deleteTarget)}>
                {del.pending ? "Deleting…" : "Delete profile"}
              </Button>
            </>
          }
        >
          <p className="sec">
            This permanently removes <strong>{deleteTarget.display_name}</strong>. This cannot be
            undone. Finished sessions keep their recorded settings, while launch profiles still
            listing it or active sessions using it prevent deletion.
          </p>
        </Modal>
      )}

      {/* Editor drawer */}
      {(editorTarget?.mode === "new" || editorProfile !== null) && (
        <StreamProfileDrawer
          profile={editorTarget?.mode === "new" ? null : editorProfile}
          token={token!}
          onClose={() => setEditorTarget(null)}
          onSaved={(saved) => {
            resource.setData((prev) => {
              const exists = prev.some((p) => p.id === saved.id);
              // Carry used_by/session_count forward: the write response is the
              // bare object, not the list projection — a straight replace
              // blanked both and re-enabled Delete on an undeletable rung.
              // Neither can change by editing the rung itself.
              return exists
                ? prev.map((p) =>
                    p.id === saved.id
                      ? { ...saved, used_by: p.used_by, session_count: p.session_count }
                      : p,
                  )
                : [...prev, saved];
            });
            setEditorTarget(null);
            addToast({ variant: "success", title: `"${saved.display_name}" saved` });
          }}
          onRequestDelete={(p) => setDeleteTarget(p)}
        />
      )}
    </section>
  );
}
