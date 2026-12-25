// admission_query.go — the candidacy predicate and its bind parameters, in one
// place. Four queries decide or explain whether a GPU may host a launch:
//
//	candidateQuery       pick the best-ranked GPU that fits          (scheduler.go step 3)
//	recheckQuery         re-assert that pick under the GPU's lock    (step 5)
//	totalsQuery          "could the fleet EVER serve this?"          (classifyReject)
//	vetoDiagQuery        which GPUs the live-VRAM veto refused       (vetoedCandidates)
//	readinessDiagQuery   which GPUs the readiness gate excluded      (readinessRejection)
//	readinessTotalsQuery could a gate-eligible GPU ever serve this?  (readinessRejection)
//
// They project different shapes and are not unified. What they share is the
// definition of a candidate: encoder/render-node binding, the optional host (and
// GPU) pin, managed-image readiness, free encode slots, the live free-VRAM veto,
// the evidence-gated readiness filter, and the codec constraint.
//
// Placeholder indices must never be worked out by hand at a call site. Two
// failures came from that arithmetic: a hard-coded `$3` that sent an int into
// `$3::uuid` and broke every locality launch, and the pick/re-check divergence
// that burns all 50 attempts and reports a spurious capacity error on an idle
// fleet (TestPickAndRecheckAgree). argset returns an index from the act of
// adding the parameter, so one cannot be written down wrongly.
//
// Parameter allocation ORDER at each site is preserved from the pre-refactor
// statements; TestAdmissionSQLMatchesPreRefactor replays 15 captured statements
// from testdata/admission_sql_pre_refactor.txt against it.
package session

import (
	"fmt"
)

// argset accumulates bind parameters and hands back each one's placeholder index
// as it is added, so no caller writes an index literal or derives one from a
// slice length. Indices are 1-based; the zero value is ready to use.
type argset struct {
	vals []any
}

// add appends v and returns the placeholder index it occupies.
func (a *argset) add(v any) int {
	a.vals = append(a.vals, v)
	return len(a.vals)
}

func (a *argset) args() []any { return a.vals }

// candidacy renders the gates deciding whether a GPU is a candidate. It carries
// the launch parameters and the resolved veto and readiness tuning so the
// queries cannot disagree about any of them.
type candidacy struct {
	p         CreateParams
	veto      VramAdmission
	readiness ReadinessAdmission
}

// One owner is enough to exclude a host. Every candidacy projection uses the
// same predicate; the reservation recheck runs it under the selected host lock.
const unrestrictedHostSQL = ` AND NOT EXISTS (
	SELECT 1 FROM host_admission_restrictions ar WHERE ar.host_id = h.id)`

// With `h.status = 'online'` this is admission.HostIsLiveSQL: a status written
// from a stale connection read must not make a disconnected host placeable (#626).
const liveHostSQL = ` AND h.agent_disconnected_at IS NULL`

// consoleAccessHoldSQL is amendment 18's placement hold (control-api.md
// §Console mode "Placement"): a host is unplaceable while its latest
// console-access report is `applying` (a recovery-actor replacement in
// flight, whatever triggered it), or while the console-config PATCH's
// `_placement_hold_pending` marker is still set (console.Store,
// SetPlacementHoldPending / cleared by agentws once a settling report
// arrives). Read straight from the console_capabilities JSONB — no Go-side
// per-host state needed, so this is restart-safe by construction: whatever
// survives in Postgres is exactly what the next query sees. A host with no
// console_capabilities row, or one with no `access` key, matches neither
// condition and is unaffected, as before this amendment.
const consoleAccessHoldSQL = ` AND NOT EXISTS (
	SELECT 1 FROM console_capabilities cc
	WHERE cc.host_id = h.id
	  AND (cc.capabilities->'access'->>'state' = 'applying'
	       OR (cc.capabilities->'_placement_hold_pending') = 'true'::jsonb))`

// pinGate restricts candidates to one host (cert bench; a derived tile's hard
// pin) and, beside a host pin only, to one GPU on it (cert bench). Empty when no
// pin is set.
func (c candidacy) pinGate(a *argset) string {
	if c.p.PinHostID == "" {
		return ""
	}
	pin := fmt.Sprintf(" AND h.id = $%d::uuid", a.add(c.p.PinHostID))
	if c.p.PinGPUIndex != nil {
		pin += fmt.Sprintf(" AND g.index = $%d::int", a.add(*c.p.PinGPUIndex))
	}
	return pin
}

// placementGate is the canonical app's current host selection, then the compat-tool gate. All
// candidate and explanation reads use it; the reservation then locks and rechecks the
// row so a concurrent removal cannot admit a new session after it commits.
func (c candidacy) placementGate(a *argset) string {
	return c.appPlacementGate(a) + c.compatGate(a) + c.driveGate(a)
}

// driveGate skips the hosts that hold a reserved library-drive root while their connection
// does not support drives, as a cordoned host is skipped (control-api.md §Library drives,
// "Which sessions carry a drive"). Empty, binding nothing, when there is no such host.
func (c candidacy) driveGate(a *argset) string {
	if len(c.p.driveBlocked) == 0 {
		return ""
	}
	return fmt.Sprintf(" AND h.id <> ALL($%d::uuid[])", a.add(c.p.driveBlocked))
}

// compatGate keeps a launch whose game has a per-game GE mapping off hosts where the tool is not
// usable (control-api.md §Compatibility tools, "Usable"). SQL twin of compat.Store.mountable; guarded by
// TestPlacementWaitsForAHostThatHasTheMappedTool. The share locks of §Usable are not taken yet (C10).
func (c candidacy) compatGate(a *argset) string {
	if c.p.CompatGameID == "" {
		return ""
	}
	i := a.add(c.p.CompatGameID)
	return fmt.Sprintf(` AND (NOT EXISTS (
		SELECT 1 FROM compat_tool_mappings m JOIN compat_tools t ON t.id = m.tool_id
		WHERE m.provider = 'steam' AND m.external_id = $%[1]d::text AND t.family = 'ge')
	OR EXISTS (
		SELECT 1 FROM compat_tool_mappings m JOIN compat_tools t ON t.id = m.tool_id
		JOIN host_compat_tools ht ON ht.host_id = h.id AND ht.sha512 = t.asset_sha512 AND ht.name = t.steam_name
		WHERE m.provider = 'steam' AND m.external_id = $%[1]d::text AND t.family = 'ge'
		  AND t.enabled AND NOT t.name_conflict AND NOT t.pin_conflict))`, i)
}

func (c candidacy) appPlacementGate(a *argset) string {
	return fmt.Sprintf(` AND EXISTS (
		SELECT 1 FROM app_placement ap
		WHERE ap.app_id = $%d::uuid
		  AND (ap.mode = 'all_eligible' OR EXISTS (
			SELECT 1 FROM app_placement_hosts aph
			WHERE aph.app_id = ap.app_id AND aph.host_id = h.id)))`, a.add(c.p.homeAppID()))
}

// codecGate is the codec constraint (control-api.md "Admission control" gate
// (c)); jsonb `?` on an array tests for a top-level string element. A statement
// about capability, not load, so unlike the veto it is in the totals probes too.
// Rendered last everywhere, so an unconstrained launch binds what it always did.
func (c candidacy) codecGate(a *argset, lead string) string {
	if c.p.RequireCodec == "" {
		return ""
	}
	return fmt.Sprintf("%s(%s ? $%d::text)", lead, gpuCodecSetSQL("g", "h", true), a.add(c.p.RequireCodec))
}

// imageGate excludes hosts that do not have the app's MANAGED image ready.
// Empty for an app with no image reference; an uninstalled ref is inert unless
// a durable exact-identity cleanup fence is removing it — see imageReadySQL.
func (c candidacy) imageGate(a *argset, lead string) string {
	if c.p.AppImage == "" {
		return ""
	}
	return lead + imageReadySQL(a.add(c.p.AppImage))
}

// vetoGate is the live free-VRAM veto, empty when switched off so the kill
// switch is exactly slots-only and Postgres never gets a bind for an
// unreferenced parameter. staleIdx is passed in because the candidate query
// binds the freshness window once for both the veto and the spread ordering.
func (c candidacy) vetoGate(a *argset, staleIdx int, lead string) string {
	if !c.veto.enabled() {
		return ""
	}
	return lead + vramVetoSQL(staleIdx, a.add(c.veto.MinFreeMB), a.add(c.veto.InflightMB))
}

// readinessGate excludes the host or GPU the stored readiness verdict blocks
// while the host's report is fresh. Empty when the gate is off (a zero-value
// candidacy), so nothing is bound that the statement would not reference.
func (c candidacy) readinessGate(a *argset, lead string) string {
	if !c.readiness.enabled() {
		return ""
	}
	return lead + readinessGateSQL(a.add(c.readiness.StaleSecs), c.p.ManagedHome)
}

// candidateQuery picks the best-ranked GPU that can host this launch — an
// unlocked read over `online` hosts only, so draining/offline are never chosen.
//
// Parameter order is load-bearing: slots, freshness window, veto floor and
// debit, policy args (then the codec preference), pin, image. The freshness
// window is always bound even with the veto off, because the spread ordering
// references it.
func (c candidacy) candidateQuery(policy PlacementPolicy) (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)
	staleIdx := a.add(c.veto.StalenessSecs)

	vetoClause := c.vetoGate(a, staleIdx, "\n\t\t   AND ")
	policyOrder, policyArgs := policy.policyOrderSQL(c.p, staleIdx, len(a.args())+1)
	for _, v := range policyArgs {
		a.add(v)
	}
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t  AND ")
	// In the WHERE, not the HAVING: the query groups by g.id, and the host's
	// columns are not functionally dependent on it.
	gate := c.readinessGate(a, "\n\t\t  AND ")
	codec := c.codecGate(a, "\n\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT g.id::text, g.host_id::text, g.index
		FROM gpus g
		JOIN hosts h ON h.id = g.host_id
		LEFT JOIN sessions s ON s.gpu_id = g.id AND s.state IN ` + activeStatesSQL + `
		WHERE h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + c.teardownHold() + schedulableBindingSQL + pin + image + gate + codec + placement + `
		GROUP BY g.id
		HAVING g.encode_slots_total - COALESCE(SUM(s.reserved_encode_slots), 0) >= $` + fmt.Sprint(slotsIdx) + vetoClause + `
		ORDER BY ` + policyOrder + `
		LIMIT 1
	`, a.args()
}

// recheckQuery re-derives ONE gpu's availability under its advisory lock, in a
// fresh statement so the READ COMMITTED snapshot is taken after the lock.
//
// The veto, image and readiness gates ride the projected boolean rather than
// the WHERE, so a mismatch reads as "does not fit" and retries. They are
// rendered by the same functions as the candidate query; that identity is what
// makes the retry loop terminate (TestPickAndRecheckAgree,
// TestReadinessGateAndRecheckAgree).
//
// The OF list is the row-lock order: host first, like every transaction that
// locks both. `OF g, h` or a bare FOR UPDATE locks the GPU first and deadlocks
// the capacity write; guarded by TestRecheckLocksHostBeforeGPU.
func (c candidacy) recheckQuery(gpuID string) (string, []any) {
	a := &argset{}
	gpuIdx := a.add(gpuID)
	slotsIdx := a.add(c.p.NeedEncodeSlots)

	vetoClause := ""
	if c.veto.enabled() {
		staleIdx := a.add(c.veto.StalenessSecs)
		vetoClause = c.vetoGate(a, staleIdx, "\n\t\t   AND ")
	}
	image := c.imageGate(a, "\n\t\t   AND ")
	gate := c.readinessGate(a, "\n\t\t   AND ")
	codec := c.codecGate(a, "\n\t\t   AND ")
	placement := c.placementGate(a)

	return `
		SELECT h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + c.teardownHold() + `
		   AND g.encode_slots_total
		         - COALESCE((SELECT SUM(x.reserved_encode_slots) FROM sessions x
		                     WHERE x.gpu_id = g.id AND x.state IN ` + activeStatesSQL + `), 0) >= $` + fmt.Sprint(slotsIdx) + vetoClause + image + gate + codec + placement + `
		FROM gpus g
		JOIN hosts h ON h.id = g.host_id
		WHERE g.id = $` + fmt.Sprint(gpuIdx) + `::uuid` + schedulableBindingSQL + `
		FOR UPDATE OF h, g
	`, a.args()
}

// totalsQuery answers "could the fleet ever serve this?" — whether any online
// GPU's totals fit, independent of current reservations.
//
// Slots-only, no veto gate: §4.1 abstains whenever vram_mb_total <= floor, so
// such a GPU is servable, and gating here turned ordinary slot exhaustion into a
// non-retryable no_host_available on an APU host. See classifyReject. The image
// gate does belong here, and so does the pin: a pinned launch cannot be served
// by another host, so counting one would make an unservable launch a
// capacity_exhausted the client retries forever.
func (c candidacy) totalsQuery() (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t\t  AND ")
	codec := c.codecGate(a, "\n\t\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT EXISTS (
			SELECT 1 FROM gpus g JOIN hosts h ON h.id = g.host_id
			WHERE h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + schedulableBindingSQL + pin + image + codec + placement + `
			  AND g.encode_slots_total >= $` + fmt.Sprint(slotsIdx) + `
		)
	`, a.args()
}

// vetoDiagQuery lists the GPUs that pass every admission gate except the veto.
// It binds only the parameters the statement references (Postgres rejects an
// unreferenced bind), so the caller applies the per-session debit in Go.
//
// The readiness gate applies here for the reason the pin and image gates do: a
// GPU the gate excluded is not one the veto refused, and reporting it as
// VRAM-vetoed sends an operator hunting a memory problem that does not exist.
func (c candidacy) vetoDiagQuery() (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)
	staleIdx := a.add(c.veto.StalenessSecs)
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t  AND ")
	gate := c.readinessGate(a, "\n\t\t  AND ")
	codec := c.codecGate(a, "\n\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT g.id::text, g.host_id::text, g.index, g.vram_mb_total, g.vram_mb_free,
		       g.vram_sampled_at,
		       (EXTRACT(EPOCH FROM (now() - g.vram_sampled_at)) * 1000)::bigint,
		       (SELECT COUNT(*) FROM sessions x
		         WHERE x.gpu_id = g.id
		           AND x.state IN ('assigned','starting','running','stopping')
		           AND (x.started_at IS NULL
		                OR x.started_at > g.vram_sampled_at - make_interval(secs => $` + fmt.Sprint(staleIdx) + `::int)))::int
		FROM gpus g
		JOIN hosts h ON h.id = g.host_id
		LEFT JOIN sessions s ON s.gpu_id = g.id AND s.state IN ` + activeStatesSQL + `
		WHERE h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + schedulableBindingSQL + pin + image + gate + codec + placement + `
		GROUP BY g.id
		HAVING g.encode_slots_total - COALESCE(SUM(s.reserved_encode_slots), 0) >= $` + fmt.Sprint(slotsIdx) + `
		ORDER BY g.id
		LIMIT 16
	`, a.args()
}

// readinessDiagQuery lists the GPUs the readiness gate excluded that would
// otherwise have been picked: candidateQuery's predicate with the gate
// inverted. Non-empty is exactly the contract's "the same query with only the
// readiness filter removed would have found a GPU" — the pick already failed,
// so no gate-eligible GPU qualified — and it is the operator log's payload.
// Never part of the totals probe.
func (c candidacy) readinessDiagQuery() (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)

	// Unlike the candidate query, nothing here orders by freshness, so the
	// veto's window is bound only when the veto clause is rendered.
	vetoClause := ""
	if c.veto.enabled() {
		staleIdx := a.add(c.veto.StalenessSecs)
		vetoClause = c.vetoGate(a, staleIdx, "\n\t\t   AND ")
	}
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t  AND ")
	blocked := "\n\t\t  AND NOT " + readinessGateSQL(a.add(c.readiness.StaleSecs), c.p.ManagedHome)
	codec := c.codecGate(a, "\n\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT g.id::text, g.host_id::text, g.index,
		       h.readiness_block_host, h.readiness_block_homes, g.readiness_blocked
		FROM gpus g
		JOIN hosts h ON h.id = g.host_id
		LEFT JOIN sessions s ON s.gpu_id = g.id AND s.state IN ` + activeStatesSQL + `
		WHERE h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + schedulableBindingSQL + pin + image + blocked + codec + placement + `
		GROUP BY g.id, h.readiness_block_host, h.readiness_block_homes
		HAVING g.encode_slots_total - COALESCE(SUM(s.reserved_encode_slots), 0) >= $` + fmt.Sprint(slotsIdx) + vetoClause + `
		ORDER BY g.id
		LIMIT 16
	`, a.args()
}

// readinessTotalsQuery is the other half of the host_not_ready decision: could
// any GPU the gate leaves eligible serve this request on totals? False means
// readiness is the sole reason nothing was placed; true means a ready GPU is
// merely full or vetoed, which is capacity_exhausted and retryable.
//
// Slots-only and pinned like totalsQuery, for the same reasons (§4.1's
// structural abstain; a pinned launch cannot be served by another host).
func (c candidacy) readinessTotalsQuery() (string, []any) {
	a := &argset{}
	slotsIdx := a.add(c.p.NeedEncodeSlots)
	pin := c.pinGate(a)
	image := c.imageGate(a, "\n\t\t\t  AND ")
	gate := "\n\t\t\t  AND " + readinessGateSQL(a.add(c.readiness.StaleSecs), c.p.ManagedHome)
	codec := c.codecGate(a, "\n\t\t\t  AND ")
	placement := c.placementGate(a)

	return `
		SELECT EXISTS (
			SELECT 1 FROM gpus g JOIN hosts h ON h.id = g.host_id
			WHERE h.status = 'online' AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported` + unrestrictedHostSQL + liveHostSQL + consoleAccessHoldSQL + schedulableBindingSQL + pin + image + gate + codec + placement + `
			  AND g.encode_slots_total >= $` + fmt.Sprint(slotsIdx) + `
		)
	`, a.args()
}
