/* ------------------------------------------------------------------ */
/* Switch                                                               */
/* ------------------------------------------------------------------ */

export interface SwitchProps {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label?: string;
  id?: string;
  disabled?: boolean;
  /** Accessible name for a bare toggle, or a more specific one for a labelled
   *  switch. It replaces the visible `label` as the accessible name, so when
   *  `label` is set it must start with that text (WCAG 2.5.3 label-in-name). */
  "aria-label"?: string;
  /** Id of the element that describes this switch (a hint under it). */
  "aria-describedby"?: string;
}

export function Switch({
  checked,
  onChange,
  label,
  id,
  disabled,
  "aria-label": ariaLabel,
  "aria-describedby": describedBy,
}: SwitchProps) {
  const switchId = id ?? (label ? label.toLowerCase().replace(/\s+/g, "-") : undefined);
  return (
    <label className={`switch-row${disabled ? " is-disabled" : ""}`}>
      {/* A span, not a nested <label>: the input must bind to the row's label so
          the visible text names it (nested labels are invalid; it bound to this one). */}
      <span className="switch">
        <input
          id={switchId}
          type="checkbox"
          checked={checked}
          onChange={(e) => onChange(e.target.checked)}
          disabled={disabled}
          aria-label={ariaLabel}
          aria-describedby={describedBy}
        />
        <span className="track" />
        <span className="thumb" />
      </span>
      {label && <span className="switch-label">{label}</span>}
    </label>
  );
}
