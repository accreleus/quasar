// Shared input field controls rendered by DescribedSettings.tsx.
import { useEffect, useRef, useState } from "react";
import type { RegionInputWire } from "../../../../api/me";
import { SegmentedControl } from "../../../../components/SegmentedControl";
import { SliderField } from "../../../../components/SliderField";
import { Switch } from "../../../../components/Switch";
import { SelectField } from "../../../../components/TextField";
import { MOUSE_SENSITIVITY_MAX, MOUSE_SENSITIVITY_MIN } from "../../../../input/mouseScale";
import { rawMouseSupported } from "../../../../input/support";
import { KEYBOARDS } from "../../../../lib/region/options";
import "../../../../styles/account-input.css";

type Input = NonNullable<RegionInputWire["input"]>;
export type MatchCursor = NonNullable<Input["match_cursor"]>;

export const MATCH_OPTIONS: { value: MatchCursor; label: string }[] = [
  { value: "auto", label: "Auto" },
  { value: "on", label: "Always on" },
  { value: "off", label: "Off" },
];

const MATCH_HINT: Record<MatchCursor, string> = {
  auto: "Auto turns this on for desktops and off for games. On, the cursor stays under your pointer when the stream is bigger or smaller than your window.",
  on: "On for every launch, games included. Some games that lock the cursor feel slower with it on.",
  off: "Off for every launch. The stream gets your mouse movement as it is, so the cursor can run ahead of your pointer when the stream is bigger than your window.",
};

export const SAVED = "Saved. Applies from your next launch.";
// A keyboard or region change closes an idle Steam (control-api.md §Saving ends an idle Steam).
export const IDLE_STEAM_CLOSED = " Your idle Steam was closed so it picks this up.";
const SENS_STEP = 0.125;
const SAVE_DELAY_MS = 400;

// The slider moves in powers of two, so 1× sits in the middle of 0.25× to 4×.
const toPosition = (sensitivity: number) => Math.log2(sensitivity);
const fromPosition = (position: number) => Math.round(2 ** position * 1000) / 1000;
export const showSensitivity = (v: number) => `${Number(v.toFixed(2))}×`;

type Keyboard = NonNullable<Input["keyboard"]>;

const layoutName = (layout: string) => KEYBOARDS.find((k) => k.layout === layout)?.label ?? layout;
// The layout's variants (the basic one always first), plus the stored one as itself when the list does not carry it.
const variantsOf = (layout: string, variant: string): readonly (readonly [string, string])[] => {
  const listed = KEYBOARDS.find((k) => k.layout === layout)?.variants ?? [["", "Default"]];
  return listed.some(([v]) => v === variant) ? listed : [...listed, [variant, variant]];
};
const variantName = ({ layout, variant }: Keyboard) =>
  variantsOf(layout, variant).find(([v]) => v === variant)?.[1] ?? variant;

// Unset shows the install's keyboard (Variant locked to it) until a layout is picked; the first
// option puts it back with `keyboard: null`. A layout change resets the variant, as the admin card does.
// The pick is held in a draft until its save settles and holds both selects shut meanwhile,
// so a second pick is always made against the first, never the stored value.
export function KeyboardFields({
  mine,
  install,
  disabled,
  onSave,
}: {
  mine: Keyboard | null;
  install: Keyboard;
  disabled: boolean;
  onSave: (patch: Partial<Input>, saved: string) => Promise<void>;
}) {
  const [draft, setDraft] = useState<{ value: Keyboard | null } | null>(null);
  const current = draft ? draft.value : mine;
  const shown = current ?? install;
  const layouts =
    !current || KEYBOARDS.some((k) => k.layout === current.layout)
      ? KEYBOARDS
      : [...KEYBOARDS, { layout: current.layout, label: current.layout, variants: [] }];
  const save = async (value: Keyboard | null) => {
    if (draft) return;
    setDraft({ value });
    try {
      await onSave(
        { keyboard: value },
        value
          ? `Saved. Your next launch uses ${layoutName(value.layout)}, ${variantName(value)}.`
          : "Saved. Your next launch uses the install’s keyboard.",
      );
    } finally {
      setDraft(null);
    }
  };
  return (
    <>
      <div className="grid g2 os-field-wide">
        <SelectField
          label="Layout"
          id="keyboard-layout"
          value={current?.layout ?? ""}
          disabled={disabled || draft !== null}
          aria-describedby="keyboard-hint"
          onChange={(e) => void save(e.target.value ? { layout: e.target.value, variant: "" } : null)}
        >
          <option value="">Same as the install ({layoutName(install.layout)})</option>
          {layouts.map((k) => (
            <option key={k.layout} value={k.layout}>{k.label}</option>
          ))}
        </SelectField>
        <SelectField
          label="Variant"
          id="keyboard-variant"
          value={shown.variant}
          disabled={disabled || draft !== null || !current}
          aria-describedby="keyboard-hint"
          onChange={(e) => void save({ layout: shown.layout, variant: e.target.value })}
        >
          {variantsOf(shown.layout, shown.variant).map(([v, name]) => (
            <option key={v} value={v}>{name}</option>
          ))}
        </SelectField>
      </div>
      <p className="hint mt3" id="keyboard-hint">
        Desktops are set to this layout at every launch, over their own keyboard setting.
      </p>
    </>
  );
}

// `label`, `help` and `options` are the settings descriptor's, where it serves them.
export function MatchCursorField({
  value,
  disabled,
  onChange,
  label = "Match cursor to my window",
  help,
  options = MATCH_OPTIONS,
}: {
  value: MatchCursor;
  disabled: boolean;
  onChange: (v: MatchCursor) => void;
  label?: string;
  help?: string;
  options?: { value: MatchCursor; label: string }[];
}) {
  return (
    <div className="field">
      <span className="label" id="match-cursor-l">{label}</span>
      <SegmentedControl
        options={options}
        value={value}
        onChange={onChange}
        aria-labelledby="match-cursor-l"
        activation="manual"
        disabled={disabled}
      />
      <p className="hint">{help || MATCH_HINT[value]}</p>
    </div>
  );
}

// Chrome and Edge only: elsewhere the switch stays, disabled, with the reason under it (DESIGN.md "Unavailable toggle").
export function RawMouseField({
  checked,
  disabled,
  onChange,
  label = "Raw mouse input (no acceleration)",
  help,
}: {
  checked: boolean;
  disabled: boolean;
  onChange: (v: boolean) => void;
  label?: string;
  help?: string;
}) {
  const supported = rawMouseSupported();
  return (
    <div className="mt4">
      <div className="ac-sw">
        <Switch
          id="raw-mouse"
          label={label}
          checked={supported && checked}
          onChange={onChange}
          disabled={disabled || !supported}
          aria-describedby="raw-mouse-hint"
        />
      </div>
      <p className="hint mt3" id="raw-mouse-hint">
        {supported
          ? (help || "Moves the cursor exactly as your mouse does, with your system’s acceleration off. Works in Chrome and Edge.")
          : "Not available in this browser. Use Chrome or Edge for raw input."}
      </p>
    </div>
  );
}

// Shows the slider's position at once, saves once it has rested, and keeps showing it until the save settles.
export function SensitivityField({
  value,
  disabled,
  onSave,
  label = "Sensitivity",
  help,
  min = MOUSE_SENSITIVITY_MIN,
  max = MOUSE_SENSITIVITY_MAX,
}: {
  value: number;
  disabled: boolean;
  onSave: (v: number) => Promise<void>;
  label?: string;
  help?: string;
  min?: number;
  max?: number;
}) {
  const [draft, setDraft] = useState<number | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);

  const shown = draft ?? value;
  const move = (position: number) => {
    const next = fromPosition(position);
    setDraft(next);
    clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      void onSave(next).finally(() => setDraft((d) => (d === next ? null : d)));
    }, SAVE_DELAY_MS);
  };

  return (
    <div className="os-field mt5">
      <SliderField
        label={label}
        id="mouse-sensitivity"
        min={toPosition(min)}
        max={toPosition(max)}
        step={SENS_STEP}
        value={toPosition(shown)}
        onChange={move}
        valueText={showSensitivity(shown)}
        ticks={[min, 1, max].map(showSensitivity)}
        disabled={disabled}
      />
      {help && <p className="hint mt3">{help}</p>}
    </div>
  );
}
