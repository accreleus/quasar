// Runtime tab (handoff §A.10): image, arguments, environment, and the storage
// this app launches with. A derived tile has none of its own: the reconciler
// keeps its runtime_spec empty and the launch path merges the parent's, so the
// tab shows what it will run with rather than controls that write nowhere.
//
// Read mergeRuntimePreset (control-plane/internal/session/runtime_preset.go)
// before changing what layers over what.

import type { ComponentProps } from "react";
import { Link } from "react-router-dom";
import type { AdminApp, RuntimePreset, StorageProvider } from "../../../../api/types";
import { Button } from "../../../../components/Button";
import { IconClose, IconPlus } from "../../../../components/icons";
import { Switch } from "../../../../components/Switch";
import { SelectField, TextField } from "../../../../components/TextField";
import { imageFieldPlaceholder } from "../imagePlaceholder";
import { parseSpec } from "../runtimeSpec";
import { CompatToolSection } from "./CompatToolSection";
import { Fact, Section } from "./primitives";
import { specFlag, withSpecFlag, type AppDraft, type DraftErrors } from "./appDraft";

// The control is per host (Fleet › Hosts); this is the read-only explanation.
// "volume" is unreachable (#473, migration 0068) but stays because the frozen
// protocol/openapi.yaml enum still lists it and this Record is exhaustive.
const STORAGE_PROVIDER_HINT: Record<StorageProvider, string> = {
  auto: "host directories under each host's storage root",
  local: "host directories under each host's storage root",
  volume: "removed docker-volume driver (#473), treated as local",
};

interface RuntimeTabProps {
  draft: AppDraft;
  onChange: (draft: AppDraft) => void;
  errors: DraftErrors;
  app: AdminApp | null;
  parent: AdminApp | null;
  presets: RuntimePreset[];
  /** Instance-wide, read-only here. Null when the settings read failed. */
  storageProvider: StorageProvider | null;
  /** Enabled Steam provider apps in the catalog; null until loaded. Sharing needs exactly one. */
  steamProviders?: number | null;
  /** A derived Steam game's own tool; null for any other tile. */
  compat?: ComponentProps<typeof CompatToolSection> | null;
}

export function RuntimeTab({
  draft,
  onChange,
  errors,
  app,
  parent,
  presets,
  storageProvider,
  steamProviders = null,
  compat,
}: RuntimeTabProps) {
  if (parent && app) {
    const parentSpec = parseSpec(parent.runtime_spec);
    const parentPreset = presets.find((p) => p.id === parent.runtime_preset_id) ?? null;
    return (
      <>
        <Section title="Runtime" desc="Merged from the parent tile at launch.">
          <div className="note">
            <div>
              This tile is discovered under <strong>{parent.name}</strong> and contributes no runtime
              of its own. Image, arguments, environment and mounts all come from the parent. Edit{" "}
              <Link to={`/admin/library/apps/${parent.id}/runtime`}>{parent.name}</Link> to change
              what it launches with.
            </div>
          </div>
          <div className="ae-facts">
            <Fact label="Image">
              <span className="mono">{parentSpec.image || "inherited from the preset"}</span>
            </Fact>
            <Fact label="Runtime preset">
              {parentPreset ? (
                <Link to={`/admin/library/presets?preset=${parentPreset.id}`}>{parentPreset.name}</Link>
              ) : (
                <span className="muted">None</span>
              )}
            </Fact>
            <Fact label="Managed home">
              {app.effective_managed_home ? (
                <span className="mono">{app.effective_home_container_path || "mounted"}</span>
              ) : (
                <span className="muted">None</span>
              )}
            </Fact>
            <Fact label="Own runtime spec">
              <span className="mono">{JSON.stringify(app.runtime_spec ?? {})}</span>
            </Fact>
          </div>
        </Section>
        {compat && <CompatToolSection {...compat} />}
      </>
    );
  }

  const preset = presets.find((p) => p.id === draft.runtimePresetId) ?? null;
  const presetEnvKeys = Object.keys(preset?.env ?? {});
  // The launch ORs the preset's managed home in (control-api.md, runtime presets), so the
  // stored false of a preset-linked app is not what runs.
  const presetHome = !!preset?.managed_home;
  const managedHome = draft.managedHome || presetHome;
  // Same rule as the launch (mergeManagedHome): an app with no path of its own (empty or the schema
  // default) takes the preset's. Shown as a hint only; the field stays on what the app stores.
  const homePath =
    preset?.home_container_path && (!draft.containerPath || draft.containerPath === "/home/quasar")
      ? preset.home_container_path
      : draft.containerPath;
  const overridden = draft.env.filter(([k]) => presetEnvKeys.includes(k.trim())).length;

  const setArgs = (args: string[]) => onChange({ ...draft, args });
  const setEnv = (env: [string, string][]) => onChange({ ...draft, env });
  const setMounts = (mounts: string[]) => onChange({ ...draft, mounts });

  return (
    <>
      <Section
        title="Runtime"
        desc="Image, arguments and environment. What you set here layers on top of the preset."
      >
        <SelectField
          label="Runtime preset"
          value={draft.runtimePresetId}
          onChange={(e) => onChange({ ...draft, runtimePresetId: e.target.value })}
          hint="Reusable image, environment and storage defaults, managed under Runtime presets."
        >
          <option value="">None, configure everything here</option>
          {presets.map((p) => (
            <option key={p.id} value={p.id}>
              {p.name}
            </option>
          ))}
        </SelectField>
        {preset && (
          <div className="note">
            <div>
              Values below <strong>layer on top of the preset</strong>. Environment merges with the
              app winning on a shared key; mounts and launch arguments append.
            </div>
          </div>
        )}

        <div>
          <TextField
            label="Image"
            mono
            value={draft.image}
            onChange={(e) => onChange({ ...draft, image: e.target.value })}
            placeholder={imageFieldPlaceholder(!!draft.runtimePresetId)}
            hint={preset ? "Leave blank to use the preset image." : undefined}
            aria-invalid={!!errors.image}
          />
          {errors.image && <p className="form-error">{errors.image}</p>}
        </div>

        <div className="field">
          <span className="label">Launch arguments</span>
          <div className="kv">
            {draft.args.map((arg, i) => (
              <div key={i} style={{ width: "100%" }}>
                <div className="kv-row">
                  <input
                    className={`input mono${errors[`arg_${i}`] ? " input-error" : ""}`}
                    value={arg}
                    onChange={(e) => setArgs(draft.args.map((a, idx) => (idx === i ? e.target.value : a)))}
                    placeholder="--flag=value"
                    aria-label={`Argument ${i + 1}`}
                  />
                  <button
                    className="kv-del"
                    aria-label="Remove argument"
                    onClick={() => setArgs(draft.args.filter((_, idx) => idx !== i))}
                    type="button"
                  >
                    <IconClose width={14} height={14} />
                  </button>
                </div>
                {errors[`arg_${i}`] && <p className="form-error">{errors[`arg_${i}`]}</p>}
              </div>
            ))}
            <Button variant="ghost" size="sm" type="button" onClick={() => setArgs([...draft.args, ""])}>
              <IconPlus width={13} height={13} />
              Add argument
            </Button>
          </div>
        </div>

        <div className="field">
          <span className="label">Environment variables</span>
          {preset && (
            <span className="hint">
              Merged over the preset&rsquo;s. A key set here wins.{" "}
              {overridden} of the preset&rsquo;s {presetEnvKeys.length} keys overridden.
            </span>
          )}
          <div className="kv">
            {draft.env.map(([k, v], i) => (
              <div key={i} style={{ width: "100%" }}>
                <div className="kv-row">
                  <input
                    className={`input mono${errors[`env_key_${i}`] ? " input-error" : ""}`}
                    style={{ maxWidth: 200 }}
                    value={k}
                    onChange={(e) =>
                      setEnv(draft.env.map((entry, idx) => (idx === i ? [e.target.value, entry[1]] : entry)))
                    }
                    placeholder="KEY"
                    aria-label={`Env key ${i + 1}`}
                  />
                  <input
                    className="input mono"
                    value={v}
                    onChange={(e) =>
                      setEnv(draft.env.map((entry, idx) => (idx === i ? [entry[0], e.target.value] : entry)))
                    }
                    placeholder="value"
                    aria-label={`Env value ${i + 1}`}
                  />
                  <button
                    className="kv-del"
                    aria-label="Remove variable"
                    onClick={() => setEnv(draft.env.filter((_, idx) => idx !== i))}
                    type="button"
                  >
                    <IconClose width={14} height={14} />
                  </button>
                </div>
                {errors[`env_key_${i}`] && <p className="form-error">{errors[`env_key_${i}`]}</p>}
              </div>
            ))}
            <Button
              variant="ghost"
              size="sm"
              type="button"
              onClick={() => setEnv([...draft.env, ["", ""]])}
            >
              <IconPlus width={13} height={13} />
              Add variable
            </Button>
          </div>
        </div>
      </Section>

      {/* The server stamps an image-managed preset's flags onto the app on every write (#171), so the
          controls would write nowhere. The preset DTO does not say which presets are managed, so any
          preset hides the group (a contract field would let admin-authored presets keep it). */}
      {!draft.runtimePresetId && (
        <Section title="Container" desc="Flags for an app that brings its own image.">
          <Switch
            checked={draft.gpu}
            onChange={(gpu) => onChange({ ...draft, gpu })}
            label="GPU access"
            id="container-gpu"
          />
          <span className="hint">Passes the host's GPU into the container. Off, the app cannot use it.</span>
          <Switch
            checked={specFlag(draft, "no_new_privileges")}
            onChange={(on) => onChange(withSpecFlag(draft, "no_new_privileges", on))}
            label="Block privilege escalation"
            id="container-no-new-privileges"
          />
          <span className="hint">
            On by default. Turn it off only for an image whose startup scripts run sudo; the session
            otherwise streams a black screen. A host can refuse the opt-out.
          </span>
          <Switch
            checked={specFlag(draft, "systempaths_unconfined")}
            onChange={(on) => onChange(withSpecFlag(draft, "systempaths_unconfined", on))}
            label="Unmask /proc and /sys"
            id="container-systempaths-unconfined"
          />
          <span className="hint">
            Off by default. It weakens the container's isolation from the host: turn it on only for desktop images that run Flatpak. A host can refuse it.
          </span>
        </Section>
      )}

      <Section
        title="Storage"
        desc="A persistent home directory per user, plus anything extra this app needs mounted."
      >
        <Switch
          checked={managedHome}
          onChange={(managedHome) => onChange({ ...draft, managedHome })}
          disabled={presetHome}
          label="Managed home"
          id="managed-home"
        />
        <span className="hint">
          Provisions a per-user home mounted into the container. Data lives outside the container,
          under the storage root of whichever host runs the session.
          {presetHome && " The runtime preset provides it, so it stays on."}
        </span>
        {managedHome && (
          <TextField
            label="Mount path inside container"
            mono
            value={draft.containerPath}
            onChange={(e) => onChange({ ...draft, containerPath: e.target.value })}
            placeholder="/home/quasar"
            hint={
              homePath !== draft.containerPath
                ? `The runtime preset mounts the home at ${homePath}. The app uses that path while this field is empty or /home/quasar.`
                : "Where the home appears inside the container, not where the data is stored."
            }
          />
        )}
        {managedHome &&
          ((draft.kind === "desktop" && draft.libraryProvider === "") || draft.shareSteamLibrary) && (
          <>
            <Switch
              checked={draft.shareSteamLibrary}
              onChange={(shareSteamLibrary) => onChange({ ...draft, shareSteamLibrary })}
              label="Share the user's Steam library"
              id="share-steam-library"
            />
            <span className="hint">
              Steam inside this desktop uses the user's own Steam library: account, games and saves.
              While it is open, the user's Steam games cannot start. Turn this on only once every
              host runs Quasar 0.5.2 or later.
            </span>
            {draft.shareSteamLibrary && steamProviders !== null && steamProviders !== 1 && (
              <div className="note warn" data-testid="share-steam-no-provider">
                <div>
                  <b>
                    {steamProviders === 0
                      ? "No enabled Steam provider app."
                      : "More than one enabled Steam provider app."}
                  </b>{" "}
                  Launches of this desktop will not share the user&rsquo;s Steam library until exactly
                  one app has its Library provider set to Steam (Identity tab), is enabled, and is
                  available to the user.
                </div>
              </div>
            )}
          </>
        )}
        <div className="ae-facts">
          {storageProvider && (
            <Fact label="Storage backend">{STORAGE_PROVIDER_HINT[storageProvider]}</Fact>
          )}
          <Fact label="Set per host">
            <Link to="/admin/fleet/hosts">Fleet › Hosts</Link>
          </Fact>
        </div>

        <div className="field">
          <span className="label">Extra mounts</span>
          <div className="kv">
            {draft.mounts.map((mount, i) => (
              <div key={i} style={{ width: "100%" }}>
                <div className="kv-row">
                  <input
                    className={`input mono${errors[`mount_${i}`] ? " input-error" : ""}`}
                    value={mount}
                    onChange={(e) =>
                      setMounts(draft.mounts.map((m, idx) => (idx === i ? e.target.value : m)))
                    }
                    placeholder="/host/path:/container/path"
                    aria-label={`Mount ${i + 1}`}
                  />
                  <button
                    className="kv-del"
                    aria-label="Remove mount"
                    onClick={() => setMounts(draft.mounts.filter((_, idx) => idx !== i))}
                    type="button"
                  >
                    <IconClose width={14} height={14} />
                  </button>
                </div>
                {errors[`mount_${i}`] && <p className="form-error">{errors[`mount_${i}`]}</p>}
              </div>
            ))}
            <Button
              variant="ghost"
              size="sm"
              type="button"
              onClick={() => setMounts([...draft.mounts, ""])}
            >
              <IconPlus width={13} height={13} />
              Add mount
            </Button>
          </div>
          {preset && (
            <span className="hint">Appended to whatever the runtime preset already mounts.</span>
          )}
        </div>
      </Section>
    </>
  );
}
