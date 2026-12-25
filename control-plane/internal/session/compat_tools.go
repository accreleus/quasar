package session

import (
	"context"
	"errors"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/compat"
)

// compatReadTimeout bounds each launch-path compat query; slowness is handled like an error.
// A var so a test can shorten it.
var compatReadTimeout = 2 * time.Second

// These become the session's error_message, so they are written for the user.
var (
	errCompatMappingUnread    = errors.New("the compatibility tool setting for this game could not be read; try launching it again")
	errCompatToolsUnsupported = errors.New("the host's agent is too old to use the compatibility tool this game needs; an admin must update that host")
)

// compatToolsFor is the session_assign.compat_tools of a Steam-family session, nil for any other
// app. Fail-open: a failed read sends nothing and the session gets Steam's own default. A launch
// placed for a game mapped to a GE tool therefore never comes here.
// semantics: control-api.md §Compatibility tools, "What the session receives".
func (c *Coordinator) compatToolsFor(appID, hostID string) *agentws.CompatToolsSpec {
	if c.store == nil || c.store.pool == nil {
		return nil
	}
	ctx, cancel := context.WithTimeout(c.ctx, compatReadTimeout)
	defer cancel()
	app, err := c.store.GetLaunchApp(ctx, appID)
	if err != nil {
		c.log.Warn("compat tools: reading the app failed; the session gets Steam's default", "app_id", appID, "err", err)
		return nil
	}
	if !app.SteamFamily {
		return nil
	}
	// Advisory: the spec that goes on the wire is read again under the tool rows' share locks
	// by fitCompatTools, once the connection is known to take it.
	entries, mount, err := compat.NewStore(c.store.pool).Entries(ctx, hostID)
	if err != nil {
		c.log.Warn("compat tools: reading the mapping failed; the session gets Steam's default", "app_id", appID, "err", err)
		return nil
	}
	return compatSpec(entries, mount)
}

func compatSpec(entries []compat.Entry, mount []string) *agentws.CompatToolsSpec {
	spec := &agentws.CompatToolsSpec{Mount: append([]string{}, mount...), Entries: make([]agentws.CompatToolEntry, 0, len(entries))}
	for _, e := range entries {
		spec.Entries = append(spec.Entries, agentws.CompatToolEntry{AppID: e.AppID, Name: e.Name, Forced: e.Forced})
	}
	return spec
}

// fitCompatTools keeps compat_tools only on a connection that advertised compat_tools_v1, re-reads
// it under the tool rows' share locks and records the mounted names on the session in the same
// transaction (compat.Store.Assign). An adoption keeps the parked session's names, which the claim
// copied (adoptRuntime): the Steam it adopts mounted them when it started. It is re-read only when
// Required, because the agent may build it fresh. An error fails the launch, which must not run
// without its game's mapped GE tool: the tool is no longer usable on the host, or the spec is
// Required and the read failed or the connection cannot take it. Any other failed read is fail-open:
// it sends nothing, records nothing, and the session gets Steam's own default.
func (c *Coordinator) fitCompatTools(a agentws.SessionAssignCmd, epoch agentws.HomeCommandEpoch, hostID string) (agentws.SessionAssignCmd, error) {
	if a.CompatTools == nil {
		return a, nil
	}
	if e, ok := epoch.(interface{ SupportsCompatTools() bool }); !ok || !e.SupportsCompatTools() {
		if a.CompatTools.Required {
			return a, errCompatToolsUnsupported
		}
		a.CompatTools = nil
		return a, nil
	}
	if a.AdoptSessionID != "" && !a.CompatTools.Required {
		return a, nil
	}
	ctx, cancel := context.WithTimeout(c.ctx, compatReadTimeout)
	defer cancel()
	entries, mount, err := compat.NewStore(c.store.pool).Assign(ctx, a.SessionID, hostID)
	var missing *compat.ToolMissingError
	if errors.As(err, &missing) {
		return a, err
	}
	if err != nil && a.CompatTools.Required {
		c.log.Error("compat tools: reading the mapping under lock failed; failing the launch, its game maps to a GE tool", "session_id", a.SessionID, "err", err)
		return a, errCompatMappingUnread
	}
	if err != nil {
		c.log.Warn("compat tools: reading the mapping under lock failed; the session gets Steam's default", "session_id", a.SessionID, "err", err)
		a.CompatTools = nil
		return a, nil
	}
	a.CompatTools = compatSpec(entries, mount)
	return a, nil
}
