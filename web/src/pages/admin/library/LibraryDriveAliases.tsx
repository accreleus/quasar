// The alias list of a drive, shared by its add form and its edit dialog. Quasar cannot
// check an alias (control-api.md §Library drives), so a new one needs the admin's word.

import { CopyableCommand } from "../../../components/CopyableCommand";
import { Checkbox, TextareaField } from "../../../components/TextField";
import { aliasCommand } from "./libraryDrivesDerived";

interface LibraryDriveAliasesProps {
  id: string;
  hostPath: string;
  value: string;
  onChange: (value: string) => void;
  /** The listed aliases the drive does not have yet. */
  added: string[];
  confirmed: boolean;
  onConfirm: (confirmed: boolean) => void;
  error?: string;
}

export function LibraryDriveAliases({
  id,
  hostPath,
  value,
  onChange,
  added,
  confirmed,
  onConfirm,
  error,
}: LibraryDriveAliasesProps) {
  return (
    <div>
      <TextareaField
        label="Aliases"
        id={id}
        className="mono"
        rows={2}
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder="/mnt/pool/games"
        hint="Every other path on the host that leads to this directory or into it, one per line: a symlink, a second mount of the disk, a pooled path."
        aria-invalid={!!error}
        aria-describedby={error ? `${id}-error` : undefined}
      />
      {error && <p className="apps-field-err" id={`${id}-error`} role="alert">{error}</p>}
      {added.length > 0 && (
        <div className="mt3">
          <CopyableCommand
            label="Quasar cannot check an alias. Run this on the host: each alias must show what is in the drive's directory, or a part of it."
            text={aliasCommand(hostPath, added)}
          />
          <div className="mt3">
            <Checkbox
              id={`${id}-confirm`}
              label="I looked at each new alias on the host, and it leads to this directory or into it"
              checked={confirmed}
              onChange={onConfirm}
            />
          </div>
        </div>
      )}
    </div>
  );
}
