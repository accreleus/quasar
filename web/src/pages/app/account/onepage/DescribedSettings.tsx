// Settings the server describes (control-api.md §Settings descriptor). The descriptor says which
// fields a group has, what to call them and what is valid; controls and layout are the client's.
// Values are read and written on the typed route, one changed field per PATCH.

import { Fragment, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { ApiError } from "../../../../api/client";
import { getRegionInput, patchRegionInput, type RegionInputWire, type SettingsDescriptorWire } from "../../../../api/me";
import { ResourceStates } from "../../../../components/ResourceStates";
import { SelectField, Switch, TextField } from "../../../../components/TextField";
import { LANGUAGES, REGION_FORMATS, formatExample, nameOf, withSaved } from "../../../../lib/region/options";
import { browserZone, buildZones, clockIn, offsetLabel, zoneFor } from "../../../../lib/region/zones";
import { useResource } from "../../../../lib/resource/react";
import { probeRegion } from "../../../../webrtc/capability";
import "../../../../styles/account-input.css";
import {
  IDLE_STEAM_CLOSED, KeyboardFields, MATCH_OPTIONS, MatchCursorField, RawMouseField, SAVED, SensitivityField,
  showSensitivity, type MatchCursor,
} from "./InputSection";
import { TimezonePicker } from "./TimezonePicker";
import { WorldMap } from "./WorldMap";

export type DescribedGroup = SettingsDescriptorWire["groups"][number];
type Field = DescribedGroup["fields"][number];
type Value = string | number | boolean | null;
type Patch = Pick<RegionInputWire, "region" | "input">;

interface Binding {
  part: "region" | "input";
  key: string;
  /** The kinds this client can write the value with. */
  kinds: readonly Field["kind"][];
  /** The control's DOM id, which settings search targets. */
  dom: string;
  heading?: "Mouse" | "Gamepad";
}

// The `region_input` field ids, matched whole. A Map, so an id such as "constructor" finds nothing.
const REGION_INPUT = new Map<string, Binding>([
  ["region.timezone", { part: "region", key: "timezone", kinds: ["timezone"], dom: "tz-label" }],
  ["region.language", { part: "region", key: "language", kinds: ["choice", "text"], dom: "region-language" }],
  ["region.region_format", { part: "region", key: "region_format", kinds: ["choice", "text"], dom: "region-format" }],
  ["input.match_cursor", { part: "input", key: "match_cursor", kinds: ["choice"], dom: "match-cursor-l", heading: "Mouse" }],
  ["input.mouse_sensitivity", { part: "input", key: "mouse_sensitivity", kinds: ["number"], dom: "mouse-sensitivity", heading: "Mouse" }],
  ["input.raw_mouse", { part: "input", key: "raw_mouse", kinds: ["toggle"], dom: "raw-mouse", heading: "Mouse" }],
  ["input.flip_scroll", { part: "input", key: "flip_scroll", kinds: ["toggle"], dom: "flip-scroll", heading: "Mouse" }],
  ["input.nintendo_layout", { part: "input", key: "nintendo_layout", kinds: ["toggle"], dom: "nintendo-layout", heading: "Gamepad" }],
]);

const bindingOf = (f: Field) => {
  if (f.resource !== "region_input") return undefined;
  const b = REGION_INPUT.get(f.id);
  if (!b?.kinds.includes(f.kind)) return undefined;
  if (f.kind === "number" && (f.constraints?.min == null || f.constraints.max == null)) return undefined;
  return b;
};

/** The groups to render, or null to keep the built-in screens: no descriptor, or one that never
 *  names a resource this client knows. */
export function describedGroups(descriptor: SettingsDescriptorWire | undefined): DescribedGroup[] | null {
  if (!descriptor?.groups?.some((g) => g.fields.some((f) => f.resource === "region_input"))) return null;
  return descriptor.groups
    .map((g) => ({ ...g, fields: g.fields.filter((f) => bindingOf(f)) }))
    .filter((g) => g.fields.length > 0);
}

const read = (from: Patch | undefined, part: Binding["part"], key: string): Value =>
  (from?.[part] as Record<string, Value | undefined> | undefined)?.[key] ?? null;

/** One card of described fields. `keyboard` adds the built-in layout control, which the
 *  descriptor never describes. */
export function DescribedFields({ fields, keyboard = false }: { fields: readonly Field[]; keyboard?: boolean }) {
  const res = useResource<RegionInputWire>({ label: "your settings", fetch: ({ token }) => getRegionInput(token) });
  const [status, setStatus] = useState<{ ok: boolean; text: string } | null>(null);
  // Picks shown before their save settles, by field id.
  const [drafts, setDrafts] = useState<Record<string, Value>>({});
  const browserTz = useMemo(browserZone, []);
  const browserLang = useMemo(() => probeRegion().language ?? null, []);

  // One PATCH at a time: each response carries the whole resource, so a late one would revert a later field.
  const queue = useRef<Promise<void>>(Promise.resolve());
  const send = (patch: Patch, saved: string = SAVED): Promise<void> => {
    const run = queue.current.then(async () => {
      setStatus(null);
      try {
        const r = await res.mutate(({ token }) => patchRegionInput(token, patch), (_, r) => r);
        setStatus({ ok: true, text: r.parked_session_stopped ? saved + IDLE_STEAM_CLOSED : saved });
      } catch (e) {
        setStatus({ ok: false, text: e instanceof ApiError ? e.message : "Could not save your settings." });
      }
    });
    queue.current = run;
    return run;
  };

  const data = res.data;
  const current = (id: string, b: Binding): Value => (id in drafts ? drafts[id]! : read(data, b.part, b.key));
  const save = (f: Field, b: Binding, value: Value, saved?: string): Promise<void> => {
    if (f.read_only || value === current(f.id, b)) return Promise.resolve();
    setDrafts((d) => ({ ...d, [f.id]: value }));
    return send({ [b.part]: { [b.key]: value } } as Patch, saved).finally(() =>
      setDrafts((d) => {
        if (d[f.id] !== value) return d;
        const { [f.id]: _, ...rest } = d;
        return rest;
      }),
    );
  };

  // What an unset language or timezone resolves to here, for the "follow" labels and the example.
  const followedTz = browserTz ?? data?.defaults?.region?.timezone ?? "UTC";
  const followedLang = browserLang ?? data?.defaults?.region?.language ?? "en-US";
  const installFormat = data?.defaults?.region?.region_format ?? null;
  const mine = (id: string) => current(id, REGION_INPUT.get(id)!) as string | null;

  const locale = (f: Field, b: Binding): ReactNode => {
    const isFormat = b.key === "region_format";
    const value = current(f.id, b) as string | null;
    const listed = f.options?.map((o) => [o.value, o.label] as const) ?? (isFormat ? REGION_FORMATS : LANGUAGES);
    const options = value ? withSaved(listed, value) : listed;
    if (f.kind === "text") {
      return <TextControl key={f.id} field={f} id={b.dom} value={value} onSave={(v) => void save(f, b, v)}
        onInvalid={() => setStatus({ ok: false, text: `${f.label} is not an accepted value.` })} />;
    }
    const language = mine("region.language") ?? followedLang;
    const example = isFormat
      ? formatExample(value ?? installFormat ?? language, mine("region.timezone") ?? followedTz, new Date())
      : "";
    const empty = isFormat
      ? installFormat
        ? `Install default (${nameOf(options, installFormat)})`
        : `Same as language (${nameOf(LANGUAGES, language)})`
      : `Follow my browser (${browserLang ? nameOf(options, browserLang) : `install default: ${nameOf(options, followedLang)}`})`;
    return (
      <SelectField
        key={f.id}
        label={f.label}
        id={b.dom}
        value={value ?? ""}
        disabled={f.read_only}
        onChange={(e) => void save(f, b, e.target.value || null)}
        hint={
          <>
            {f.help}
            {example && <span className="rg-ex">{example}</span>}
          </>
        }
      >
        <option value="">{empty}</option>
        {options.map(([v, name]) => (
          <option key={v} value={v}>{name}</option>
        ))}
      </SelectField>
    );
  };

  const control = (f: Field, b: Binding): ReactNode => {
    const value = current(f.id, b);
    const effective = value ?? read(data?.defaults, b.part, b.key);
    const disabled = !data || f.read_only === true;
    if (b.part === "region" && b.key !== "timezone") return locale(f, b);
    switch (f.kind) {
      case "timezone":
        return (
          <TimezoneControl
            field={f}
            value={value as string | null}
            followed={followedTz}
            following={browserTz ? ", following your browser" : ", the install default"}
            disabled={disabled || f.id in drafts}
            onPick={(tz) => void save(f, b, tz)}
          />
        );
      case "number": {
        const number = (effective as number | null) ?? 1;
        return (
          <SensitivityField
            label={f.label}
            help={f.help}
            min={f.constraints!.min!}
            max={f.constraints!.max!}
            value={number}
            disabled={disabled}
            onSave={(v) => save(f, b, v, `Saved. Your next launch uses ${showSensitivity(v)} sensitivity.`)}
          />
        );
      }
      case "choice": {
        const listed = (f.options as typeof MATCH_OPTIONS | undefined) ?? MATCH_OPTIONS;
        const picked = (effective as MatchCursor | null) ?? "auto";
        return (
          <MatchCursorField
            label={f.label}
            help={f.help}
            options={listed.some((o) => o.value === picked) ? listed : [...listed, { value: picked, label: picked }]}
            value={picked}
            disabled={disabled}
            onChange={(v) => void save(f, b, v)}
          />
        );
      }
      case "text": // only the locale fields take text, and they returned above
        return null;
      case "toggle": {
        const checked = effective === true;
        if (b.key === "raw_mouse") {
          return <RawMouseField label={f.label} help={f.help} checked={checked} disabled={disabled} onChange={(v) => void save(f, b, v)} />;
        }
        const hint = f.help ? `${b.dom}-hint` : undefined;
        return (
          <div className="mt3">
            <div className="ac-sw">
              <Switch id={b.dom} label={f.label} checked={checked} disabled={disabled} aria-describedby={hint} onChange={(v) => void save(f, b, v)} />
            </div>
            {f.help && <p className="hint mt3" id={hint}>{f.help}</p>}
          </div>
        );
      }
    }
  };

  // Headings follow the fields, whatever order the server puts them in; neighbouring
  // language and region format selects sit side by side.
  const body: ReactNode[] = [];
  let heading: string | undefined;
  let pair: ReactNode[] = [];
  const flush = () => {
    if (pair.length) body.push(<div key={`pair-${body.length}`} className="grid g2 mt5 os-field-wide">{pair}</div>);
    pair = [];
  };
  for (const f of fields) {
    const b = bindingOf(f);
    if (!b) continue;
    if (b.part === "region" && b.key !== "timezone") {
      pair.push(control(f, b));
      continue;
    }
    flush();
    if (b.heading && b.heading !== heading) {
      body.push(<div key={`h-${f.id}`} className="eyebrow ac-group os-sub-h">{b.heading}</div>);
    }
    heading = b.heading;
    body.push(<Fragment key={f.id}>{control(f, b)}</Fragment>);
  }
  flush();

  return (
    <div className="card sec-card">
      <ResourceStates loading={res.loading} error={res.errorMessage} />
      {data && (
        <>
          {keyboard && data.defaults?.input?.keyboard && (
            <>
              <div className="eyebrow ac-group">Keyboard</div>
              <KeyboardFields
                mine={data.input?.keyboard ?? null}
                install={data.defaults.input.keyboard}
                disabled={false}
                onSave={(patch, saved) => send({ input: patch }, saved)}
              />
            </>
          )}
          {body}
          {/* The gap and size the two built-in sections use (account-input.css, account-onepage.css). */}
          <p className={`${status && !status.ok ? "form-error" : "muted"} ${keyboard ? "mt5" : "mt3"}`} role="status">
            {Object.keys(drafts).length ? "Saving…" : (status?.text ?? "Saved as you pick.")}
          </p>
        </>
      )}
    </div>
  );
}

const CLOCK_TICK_MS = 30_000;

/** The picker and map over the served zones, else the curated list. */
function TimezoneControl({ field, value, followed, following, disabled, onPick }: {
  field: Field;
  value: string | null;
  followed: string;
  following: string;
  disabled: boolean;
  onPick: (tz: string | null) => void;
}) {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), CLOCK_TICK_MS);
    return () => clearInterval(t);
  }, []);
  const [reveal, setReveal] = useState(0);
  const served = useMemo(() => buildZones(new Date(), field.options?.map((o) => o.value)), [field.options]);
  // A saved zone the list does not carry is listed too, so it stays selected.
  const zones = useMemo(
    () => (value && !served.some((z) => z.tz === value) ? [zoneFor(value, served, new Date()), ...served] : served),
    [served, value],
  );
  const nowZone = zoneFor(value ?? followed, zones, now);
  return (
    <div className="field">
      <span className="label" id="tz-label">{field.label}</span>
      <div className="tz-pick">
        <TimezonePicker zones={zones} value={value} followed={zoneFor(followed, zones, now)} disabled={disabled} onPick={onPick} reveal={reveal} />
        <WorldMap
          zones={zones}
          selectedTz={nowZone.tz}
          now={now}
          disabled={disabled}
          onPick={(tz) => {
            setReveal((n) => n + 1);
            onPick(tz);
          }}
        />
      </div>
      <p className="muted mt3">
        Now: {nowZone.city} ({nowZone.tz}){value === null ? following : ""}
        {nowZone.offset !== null && ` · ${clockIn(nowZone.tz, now)} · ${offsetLabel(nowZone)}`}
      </p>
      {field.help && <p className="hint">{field.help}</p>}
    </div>
  );
}

/** Free text checked against the field's constraints; saves on leaving the box. Empty clears. */
function TextControl({ field, id, value, onSave, onInvalid }: {
  field: Field;
  id: string;
  value: string | null;
  onSave: (v: string | null) => void;
  onInvalid: () => void;
}) {
  const commit = (text: string) => {
    const pattern = field.constraints?.pattern;
    if (text && pattern && !new RegExp(`^(?:${pattern})$`).test(text)) onInvalid();
    else onSave(text || null);
  };
  return (
    <TextField
      key={value ?? ""}
      id={id}
      label={field.label}
      hint={field.help}
      defaultValue={value ?? ""}
      maxLength={field.constraints?.max_length}
      readOnly={field.read_only}
      onBlur={(e) => commit(e.target.value.trim())}
      onKeyDown={(e) => {
        if (e.key === "Enter") commit(e.currentTarget.value.trim());
      }}
    />
  );
}
