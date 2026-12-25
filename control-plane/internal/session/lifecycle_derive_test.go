package session

import (
	"encoding/json"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
)

func TestDeriveTreatsAStaleSnapshotAsAbsent(t *testing.T) {
	committed, pending := "11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222"
	snap := func(stamp *string) json.RawMessage {
		m := agentws.SessionLifecycleMsg{SwapID: stamp, Revealed: true, RevealReason: strptr("app_drawn")}
		m.NeedsUser = &struct {
			Reason string `json:"reason"`
		}{"sign_in"}
		b, _ := json.Marshal(agentSnapshot{SessionLifecycleMsg: m, Conn: "c1"})
		return b
	}
	host := "h"
	local := lifecycleLocal{AgentConn: "c1"}
	s := Session{State: StateRunning, HostID: &host, SwapID: &committed, AgentLifecycle: snap(&pending)}
	got := deriveLifecycle(s, local)
	if got.ReadyToReveal || got.RevealReason != nil || string(got.NeedsUser) != "null" || *got.LaunchPhase != "booting" {
		t.Fatalf("stale stamp served: %+v", got)
	}
	s.AgentLifecycle = snap(&committed)
	// A previous connection's snapshot is absent, but the generation's reveal latch
	// is kept: a control-plane restart ("" until the agent re-registers) or a
	// reconnect before its first snapshot must not drop a revealed session to booting.
	for _, conn := range []string{"c2", ""} {
		got = deriveLifecycle(s, lifecycleLocal{AgentConn: conn})
		if string(got.NeedsUser) != "null" || got.AppLaunchState != nil {
			t.Fatalf("conn %q: snapshot from a previous connection served: %+v", conn, got)
		}
		if !got.ReadyToReveal || *got.RevealReason != "app_drawn" || *got.LaunchPhase != "ready" {
			t.Fatalf("conn %q: generation reveal latch lost: %+v", conn, got)
		}
	}
	// The latch is per generation: a previous generation's snapshot does not open this one.
	s.SwapID = &pending
	if deriveLifecycle(s, lifecycleLocal{}).ReadyToReveal {
		t.Fatal("previous generation's latch served")
	}
	s.SwapID = &committed
	got = deriveLifecycle(s, local)
	if !got.ReadyToReveal || *got.RevealReason != "app_drawn" || string(got.NeedsUser) != `{"reason":"sign_in"}` || *got.LaunchPhase != "ready" {
		t.Fatalf("current stamp not served: %+v", got)
	}
	// Before any swap both stamps are null.
	s.SwapID, s.AgentLifecycle = nil, snap(nil)
	if !deriveLifecycle(s, local).ReadyToReveal {
		t.Fatal("null stamp before any swap not served")
	}
}

func TestDeriveRevealOnlyWhileRunning(t *testing.T) {
	s := Session{State: StateStopping, RevealReason: strptr("legacy")}
	if got := deriveLifecycle(s, lifecycleLocal{}); got.ReadyToReveal || got.LaunchPhase != nil {
		t.Fatalf("stopping: %+v", got)
	}
	s.State = StateRunning
	if got := deriveLifecycle(s, lifecycleLocal{}); !got.ReadyToReveal || *got.RevealReason != "legacy" {
		t.Fatalf("latched running: %+v", got)
	}
}

func TestDeriveEndReason(t *testing.T) {
	for _, tc := range []struct {
		s    Session
		want *string
	}{
		{Session{State: StateRunning, EndReason: strptr(EndReasonHostLost)}, nil},
		{Session{State: StateStopping, EndReason: strptr(EndReasonUserStopped)}, strptr(EndReasonUserStopped)},
		{Session{State: StateStopped}, strptr(EndReasonOther)},
		{Session{State: StateFailed}, strptr(EndReasonLaunchFailed)},
	} {
		got := deriveLifecycle(tc.s, lifecycleLocal{}).EndReason
		if (got == nil) != (tc.want == nil) || got != nil && *got != *tc.want {
			t.Errorf("%s/%v: end_reason %v want %v", tc.s.State, deref(tc.s.EndReason), deref(got), deref(tc.want))
		}
	}
	if got := agentEndReason(strptr("runtime_released")); *got != EndReasonOther {
		t.Errorf("unknown agent end_reason folded to %s", *got)
	}
}

func TestDerivePhasesAndReconnectable(t *testing.T) {
	host := "h"
	if p := deriveLifecycle(Session{State: StatePending}, lifecycleLocal{}).LaunchPhase; *p != "queued" {
		t.Errorf("pending without host: %s", *p)
	}
	if p := deriveLifecycle(Session{State: StateStarting, HostID: &host}, lifecycleLocal{}).LaunchPhase; *p != "preparing" {
		t.Errorf("starting: %s", *p)
	}
	if got := deriveLifecycle(Session{State: StateRunning, Kind: "parked", RevealReason: strptr("legacy")}, lifecycleLocal{}); got.LaunchPhase != nil || got.ReadyToReveal {
		t.Errorf("parked: %+v", got)
	}
	got := deriveLifecycle(Session{State: StateRunning, HostID: &host, transportUsable: true}, lifecycleLocal{AgentConn: "c"})
	if !got.Reconnectable.Signaling || !got.Reconnectable.Transport {
		t.Errorf("connected webtransport: %+v", got.Reconnectable)
	}
	if got := deriveLifecycle(Session{State: StateRunning, HostID: &host, Transport: "webtransport"}, lifecycleLocal{AgentConn: "c"}); !got.Reconnectable.Signaling || got.Reconnectable.Transport {
		t.Errorf("webtransport with no usable endpoint: %+v", got.Reconnectable)
	}
	if got := deriveLifecycle(Session{State: StateRunning, HostID: &host}, lifecycleLocal{}); got.Reconnectable.Signaling {
		t.Errorf("agent away still reconnectable")
	}
}

func TestDeriveTerminalInProgressSwapReadsOther(t *testing.T) {
	s := Session{State: StateStopped, LastSwap: json.RawMessage(`{"swap_id":"x","outcome":"in_progress","generation":0}`)}
	var ls map[string]any
	_ = json.Unmarshal(deriveLifecycle(s, lifecycleLocal{}).LastSwap, &ls)
	if ls["outcome"] != "other" {
		t.Fatalf("outcome %v", ls["outcome"])
	}
}

func TestSessionRespSerializesLifecycleFields(t *testing.T) {
	b, err := json.Marshal(toSessionResp(Session{State: StateRunning, Revision: 7}))
	if err != nil {
		t.Fatal(err)
	}
	var m map[string]json.RawMessage
	_ = json.Unmarshal(b, &m)
	for _, k := range []string{"revision", "launch_phase", "ready_to_reveal", "reveal_reason", "needs_user", "end_reason",
		"reconnectable", "budgets", "generation", "last_swap", "stop_reason"} {
		if _, ok := m[k]; !ok {
			t.Errorf("%s not serialized", k)
		}
	}
	if string(m["revision"]) != "7" {
		t.Errorf("revision %s", m["revision"])
	}
}

func TestDeriveAppLaunchStateAndNeedsUser(t *testing.T) {
	host := "h"
	local := lifecycleLocal{AgentConn: "c1", AppLaunchState: strptr("client_only")}
	s := Session{State: StateRunning, HostID: &host}
	if got := deriveLifecycle(s, local).AppLaunchState; deref(got) != "client_only" {
		t.Errorf("metrics fallback: %v", deref(got))
	}
	m := agentws.SessionLifecycleMsg{AppLaunchState: strptr("loading_shaders")}
	m.NeedsUser = &struct {
		Reason string `json:"reason"`
	}{"eula"}
	s.AgentLifecycle, _ = json.Marshal(agentSnapshot{SessionLifecycleMsg: m, Conn: "c1"})
	got := deriveLifecycle(s, local)
	if got.AppLaunchState != nil || string(got.NeedsUser) != `{"reason":"eula"}` {
		t.Errorf("unknown snapshot value must read absent, not fall back: %+v", got)
	}
	s.State = StateStopping
	if got := deriveLifecycle(s, local); string(got.NeedsUser) != "null" {
		t.Errorf("needs_user on a stopping session: %s", got.NeedsUser)
	}
	if appLaunchState(strptr("other")) != nil {
		t.Error("app_launch_state has no other")
	}
}

// budgets.assign_timeout_s (control-api.md §Session lifecycle fields): the sum of
// the waits the coordinator runs, only while assigned and only once it began them.
func TestDeriveAssignTimeout(t *testing.T) {
	c := &Coordinator{startToRunningTimeout: defaultStartToRunningTimeout}
	began := lifecycleLocal{AssignTimeout: c.assignTimeout()}
	want := int((assignAckTimeout + startAckTimeout + defaultStartToRunningTimeout) / time.Second)
	if got := deriveLifecycle(Session{State: StateAssigned}, began).Budgets.AssignTimeoutS; got == nil || *got != want {
		t.Fatalf("assigned, waits begun: %v, want %d", intOrNil(got), want)
	}
	if got := deriveLifecycle(Session{State: StateAssigned}, lifecycleLocal{}).Budgets.AssignTimeoutS; got != nil {
		t.Fatalf("assigned, no waits begun (image preparation, a restart): %d, want null", *got)
	}
	for _, st := range []State{StatePending, StateStarting, StateRunning, StateStopping, StateStopped, StateFailed} {
		if got := deriveLifecycle(Session{State: st}, began).Budgets.AssignTimeoutS; got != nil {
			t.Errorf("%s: %d, want null", st, *got)
		}
	}
	c.startToRunningTimeout = 1500 * time.Millisecond
	if got := deriveLifecycle(Session{State: StateAssigned}, lifecycleLocal{AssignTimeout: c.assignTimeout()}).Budgets.AssignTimeoutS; got == nil || *got != 22 {
		t.Fatalf("21.5 s of waits served as %v, want 22: never shorter than the waits", intOrNil(got))
	}
}

// Amendment 118 adds one key at the end of budgets; the bytes before it are what
// a client from before it already read.
func TestBudgetsBytesBeforeAssignTimeoutUnchanged(t *testing.T) {
	b, err := json.Marshal(toSessionResp(Session{State: StateRunning}))
	if err != nil {
		t.Fatal(err)
	}
	var m map[string]json.RawMessage
	_ = json.Unmarshal(b, &m)
	const want = `{"start_timeout_s":90,"swap_ready_timeout_s":120,"app_boot_timeout_s":null,"reveal_cap_s":null,"assign_timeout_s":null}`
	if string(m["budgets"]) != want {
		t.Fatalf("budgets = %s\nwant      %s", m["budgets"], want)
	}
}

func intOrNil(p *int) any {
	if p == nil {
		return nil
	}
	return *p
}

// Every served budget is an integer of at least 1 or null (openapi.yaml
// SessionBudgets), whatever its source holds: a strict client fails its whole
// session decode on 0, a negative or a fraction.
func TestBudgetsServeAnIntegerOfAtLeastOneOrNull(t *testing.T) {
	host := "h"
	snapshot := func(fields string) json.RawMessage {
		return json.RawMessage(`{"session_id":"s","revealed":false,"conn":"c1",` + fields + `}`)
	}
	sources := []struct {
		name     string
		local    lifecycleLocal
		snapshot json.RawMessage
	}{
		{"zero", lifecycleLocal{}, snapshot(`"app_boot_timeout_s":0,"reveal_cap_s":0`)},
		{"negative", lifecycleLocal{StartTimeout: -5 * time.Second, AssignTimeout: -5 * time.Second},
			snapshot(`"app_boot_timeout_s":-3,"reveal_cap_s":-1`)},
		{"under a second", lifecycleLocal{StartTimeout: 500 * time.Millisecond, AssignTimeout: 500 * time.Millisecond},
			snapshot(`"app_boot_timeout_s":0.5,"reveal_cap_s":0.5`)},
		{"a string", lifecycleLocal{}, snapshot(`"app_boot_timeout_s":"300","reveal_cap_s":"90"`)},
	}
	for _, src := range sources {
		for _, st := range []State{StateAssigned, StateStarting, StateRunning, StateFailed} {
			src.local.AgentConn = "c1"
			s := Session{State: st, HostID: &host, AgentLifecycle: src.snapshot}
			b, err := json.Marshal(deriveLifecycle(s, src.local).Budgets)
			if err != nil {
				t.Fatal(err)
			}
			var served map[string]*json.Number
			if err := json.Unmarshal(b, &served); err != nil {
				t.Fatalf("%s, %s: %s: %v", src.name, st, b, err)
			}
			if len(served) != 5 {
				t.Fatalf("%s, %s: %d budget fields in %s, want 5", src.name, st, len(served), b)
			}
			for field, v := range served {
				if v == nil {
					if field == "start_timeout_s" || field == "swap_ready_timeout_s" {
						t.Errorf("%s, %s: %s is null, and the contract has no null for it", src.name, st, field)
					}
					continue
				}
				if n, err := v.Int64(); err != nil || n < 1 {
					t.Errorf("%s, %s: %s = %s, want an integer of at least 1 or null", src.name, st, field, v)
				}
			}
		}
	}
	// The agent's real budgets still pass through.
	s := Session{State: StateRunning, HostID: &host, AgentLifecycle: snapshot(`"app_boot_timeout_s":300,"reveal_cap_s":90`)}
	got := deriveLifecycle(s, lifecycleLocal{AgentConn: "c1"}).Budgets
	if intOrNil(got.AppBootTimeoutS) != 300 || intOrNil(got.RevealCapS) != 90 {
		t.Fatalf("real budgets: app_boot %v, reveal_cap %v; want 300 and 90", intOrNil(got.AppBootTimeoutS), intOrNil(got.RevealCapS))
	}
}
