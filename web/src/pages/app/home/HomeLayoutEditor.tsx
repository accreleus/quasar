// Edits one Home layout: the caller's own (account page) or the instance default
// (admin Settings). No mock covers it; it is the rung editor's ordered-row pattern
// (`.rung`, its move controls) with the house Switch, input and Button.
// semantics: control-api.md §Home layout

import { useState } from "react";
import { clearHomeLayout, getHomeLayout, putHomeLayout, type HomeLayout, type HomeScope, type HomeSection } from "../../../api/home";
import { useAuth } from "../../../auth/context";
import { Button } from "../../../components/Button";
import { IconArrowDown, IconArrowUp } from "../../../components/icons";
import { ResourceStates } from "../../../components/ResourceStates";
import { Switch } from "../../../components/TextField";
import { moveItem } from "../../../lib/moveItem";
import { useAdminAction } from "../../../lib/resource/action";
import { useResource } from "../../../lib/resource/react";
import { HOME_KIND_LABEL, isKnown, type HomeKind } from "./homeLayout";

const SOURCE_LINE: Record<HomeScope, Record<HomeLayout["source"], string>> = {
  "/me/home": {
    user: "You are using your own layout.",
    admin: "You are using the default your admin set.",
    builtin: "You are using the standard layout.",
  },
  "/admin/home": {
    user: "",
    admin: "Everyone without their own layout sees this.",
    builtin: "Everyone without their own layout sees the standard layout.",
  },
};

// The server counts code points; `maxLength` counts UTF-16 units, so an emoji would cost two.
const titleOk = (t: string) => t.trim().length > 0 && Array.from(t).length <= 64;

export function HomeLayoutEditor({ scope }: { scope: HomeScope }) {
  const { token } = useAuth();
  const layout = useResource<HomeLayout>(
    { label: "the Home layout", fetch: ({ token, signal }) => getHomeLayout(token, scope, signal) },
    [scope],
  );
  // null = untouched: the rows follow the server.
  const [draft, setDraft] = useState<HomeSection[] | null>(null);
  const stored = layout.data?.sections ?? [];
  const sections = draft ?? stored.filter((s) => isKnown(s.kind));
  // A read serves what a newer server stored; a write refuses the whole layout for an unknown kind or any params.
  const unsupported = stored.filter((s) => !isKnown(s.kind));
  // From the stored titles: the notice is a live region, and must not speak again at each keystroke.
  const withParams = stored.filter((s) => isKnown(s.kind) && Object.keys(s.params).length > 0);
  const source = layout.data?.source;
  const own = scope === "/me/home" ? source === "user" : source === "admin";
  const titles = (list: HomeSection[]) => list.map((s) => s.title).join(", ");
  const notice = [
    // With no row to change, a layout that is not your own cannot be saved: promise nothing about Save.
    unsupported.length > 0 &&
      `Not supported here${own || sections.length > 0 ? ", removed when you save, and cannot be added back here" : ""}: ${titles(unsupported)}`,
    withParams.length > 0 && `Extra settings not supported here, and cleared when you save: ${titles(withParams)}`,
    layout.data && stored.length === 0 && "This layout has no sections, so Home shows only the library.",
  ]
    .filter(Boolean)
    .join(". ");

  const applied = (next: HomeLayout) => {
    layout.setData(() => next);
    setDraft(null);
  };
  const save = useAdminAction(() => putHomeLayout(token ?? "", scope, sections.map((s) => ({ ...s, params: {} }))), {
    success: "Home layout saved",
    failure: "Could not save the Home layout",
    onSuccess: applied,
  });
  const clear = useAdminAction(() => clearHomeLayout(token ?? "", scope), {
    success: scope === "/me/home" ? "Back on the default layout" : "Back on the standard layout",
    failure: "Could not reset the Home layout",
    onSuccess: applied,
  });
  const busy = save.pending !== null || clear.pending !== null;
  const update = (i: number, patch: Partial<HomeSection>) =>
    setDraft(sections.map((s, j) => (j === i ? { ...s, ...patch } : s)));

  return (
    <div>
      <ResourceStates loading={layout.loading} error={layout.errorMessage} />
      {sections.map((s, i) => {
        const name = HOME_KIND_LABEL[s.kind as HomeKind];
        return (
          <div className="rung" key={s.id}>
            <span className="rank" aria-hidden="true">{i + 1}</span>
            <Switch
              checked={s.enabled}
              aria-label={`Show ${name}`}
              disabled={busy}
              onChange={(enabled) => update(i, { enabled })}
            />
            <span className="nm home-kind">{name}</span>
            <input
              className="input grow"
              aria-label={`${name} title`}
              value={s.title}
              aria-invalid={!titleOk(s.title)}
              disabled={busy}
              onChange={(e) => update(i, { title: e.target.value })}
            />
            <span className="ctl">
              <button
                type="button"
                title="Move up"
                aria-label={`Move ${name} up`}
                disabled={busy || i === 0}
                onClick={() => setDraft(moveItem(sections, i, i - 1))}
              >
                <IconArrowUp />
              </button>
              <button
                type="button"
                title="Move down"
                aria-label={`Move ${name} down`}
                disabled={busy || i === sections.length - 1}
                onClick={() => setDraft(moveItem(sections, i, i + 1))}
              >
                <IconArrowDown />
              </button>
            </span>
          </div>
        );
      })}
      {/* Mounted before it has text: a live region that arrives filled is not announced. */}
      <p className="hint m0 mt3" aria-live="polite">{notice}</p>
      {layout.data && (
        <div className="row between wrap gap3 mt3">
          <p className="hint m0" role="status">
            {source && SOURCE_LINE[scope][source]}
          </p>
          <div className="row gap2">
            {own && (
              <Button variant="ghost" size="sm" disabled={busy} onClick={() => void clear.run()}>
                {scope === "/me/home" ? "Use the default" : "Use the standard layout"}
              </Button>
            )}
            <Button
              variant="primary"
              size="sm"
              // Untouched, only your own layout is worth saving (it drops the unsupported sections);
              // any other would become a copy you never asked for.
              disabled={busy || (draft === null && !(own && unsupported.length > 0)) || !sections.every((s) => titleOk(s.title))}
              onClick={() => void save.run()}
            >
              Save
            </Button>
          </div>
        </div>
      )}
    </div>
  );
}
