package session

import (
	"bufio"
	"os"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"testing"
)

// The admission queries are pure string builders, so these tests need no
// database. That is the point of admission_query.go: before it, the only way to
// find out what SQL the scheduler sends was to run it against Postgres.

var wsRun = regexp.MustCompile(`\s+`)

// normSQL collapses whitespace so a comparison is about tokens and placeholder
// numbering, not indentation. Indentation is cosmetic here — it only affects how
// the statement reads in a log — while a changed `$N` is a behaviour change.
func normSQL(s string) string { return strings.TrimSpace(wsRun.ReplaceAllString(s, " ")) }

func withoutRH05Restriction(s string) string {
	s = strings.ReplaceAll(s, normSQL(unrestrictedHostSQL), "")
	s = strings.ReplaceAll(s, normSQL(liveHostSQL), "")
	// Amendment 18 (#395) adds the console-access placement hold beside the
	// RH05 owner restriction, in the same unconditional position. The
	// historical capture predates it.
	s = strings.ReplaceAll(s, normSQL(consoleAccessHoldSQL), "")
	// #1880 adds the teardown hold beside it, in the picks only.
	s = strings.ReplaceAll(s, normSQL(teardownHoldSQL), "")
	// RH05 #345 adds a managed-image cleanup gate inside imageReadySQL. The
	// historical SQL capture predates that gate; its exact predicate is checked
	// separately below before removing it for the legacy comparison.
	s = strings.ReplaceAll(s, normSQL(imageCleanupFencePredicate), "")
	for idx := 1; idx <= 32; idx++ {
		// #346 lets a lazy pinned digest reach the agent's on-demand pull. The
		// historical capture predates that filter; the operator launch DB
		// tests assert its behavior for eager, lazy digest and lazy template.
		s = strings.ReplaceAll(s, normSQL(lazyOnDemandAdmissionSQL("g.host_id", "$"+strconv.Itoa(idx))), "")
		s = strings.ReplaceAll(s, normSQL(imageCleanupIdentityFenceSQL(idx)), "")
		s = strings.ReplaceAll(s, normSQL("AND NOT "+removedManagedImageUnreadySQL("g.host_id", "$"+strconv.Itoa(idx))), "")
	}
	return normSQL(placementAnchorGate.ReplaceAllString(s, ""))
}

const imageCleanupFencePredicate = `AND NOT EXISTS (
	SELECT 1 FROM host_image_operation_fences f
	WHERE f.host_id = hi.host_id
	  AND f.image_id = hi.image_id
	  AND f.state = 'removing'
)`

// 0091 adds a final canonical-app bind to each admission query. Strip exactly
// that additive predicate when comparing with the pre-placement SQL capture;
// its presence and bind value are asserted separately below.
var placementAnchorGate = regexp.MustCompile(` AND EXISTS \( SELECT 1 FROM app_placement ap WHERE ap.app_id = \$[0-9]+::uuid AND \(ap.mode = 'all_eligible' OR EXISTS \( SELECT 1 FROM app_placement_hosts aph WHERE aph.app_id = ap.app_id AND aph.host_id = h.id\)\)\)`)

// admissionMatrix renders every admission query across the full configuration
// space, keyed by shape. Each entry is the normalized SQL.
func admissionMatrix() map[string][]string {
	const (
		gpuID = "11111111-1111-1111-1111-111111111111"
		host  = "22222222-2222-2222-2222-222222222222"
		user  = "33333333-3333-3333-3333-333333333333"
		app   = "44444444-4444-4444-4444-444444444444"
		image = "ghcr.io/example/app:1"
	)
	vetoOn := VramAdmission{MinFreeMB: 1024, InflightMB: 512, StalenessSecs: 20}.normalize()
	vetoOff := VramAdmission{}.normalize()

	out := map[string][]string{}
	add := func(shape, sql string) { out[shape] = append(out[shape], normSQL(sql)) }

	for _, veto := range []VramAdmission{vetoOff, vetoOn} {
		for _, pin := range []string{"", host} {
			for _, img := range []string{"", image} {
				for _, cons := range constraintVariants(pin) {
					// Readiness on is the production default (NewStore), so the
					// #304 anchors, captured from the DB suite, carry its clause.
					for _, ready := range []ReadinessAdmission{{}, {StaleSecs: defaultReadinessStaleSecs}} {
						// A managed home adds the readiness gate's homes term; the
						// #305 locality anchor is a managed-home launch.
						for _, home := range []bool{false, true} {
							p := CreateParams{
								UserID: user, AppID: app,
								NeedEncodeSlots: 1,
								PinHostID:       pin,
								AppImage:        img,
								PinGPUIndex:     cons.gpuPin,
								RequireCodec:    cons.codec,
								CodecPreference: cons.pref,
								ManagedHome:     home,
							}
							c := candidacy{p: p, veto: veto, readiness: ready}
							for _, policy := range []PlacementPolicy{PolicySpread, PolicyLocality} {
								sql, _ := c.candidateQuery(policy)
								add("candidate", sql)
							}
							sql, _ := c.recheckQuery(gpuID)
							add("recheck", sql)
							sql, _ = c.totalsQuery()
							add("totals", sql)
							sql, _ = c.vetoDiagQuery()
							add("vetodiag", sql)
							if ready.enabled() {
								sql, _ = c.readinessDiagQuery()
								add("readinessdiag", sql)
								sql, _ = c.readinessTotalsQuery()
								add("readinesstotals", sql)
							}
						}
					}
				}
			}
		}
	}
	return out
}

// constraint is one combination of the #304 gates (the codec constraint and the
// GPU pin, which is only ever set beside a host pin) and the #305 codec
// preference, which only an Auto launch carries, so never beside a codec.
type constraint struct {
	codec  string
	gpuPin *int32
	pref   []string
}

func constraintVariants(hostPin string) []constraint {
	one := int32(1)
	out := []constraint{{}, {codec: "av1"}, {pref: []string{"av1", "h265", "h264"}}}
	if hostPin != "" {
		out = append(out, constraint{gpuPin: &one}, constraint{codec: "av1", gpuPin: &one})
	}
	return out
}

// TestAdmissionSQLMatchesPreRefactor is the equivalence proof for the
// candidacy/argset extraction.
//
// testdata/admission_sql_pre_refactor.txt is NOT hand-written. It holds real
// statements captured from a Postgres `log_statement=all` run of this package's
// entire DB suite against the code as it stood BEFORE the extraction — 15
// distinct statements spanning veto on/off, host pin, managed-image readiness
// and both placement policies. Every one of them must still be producible by the
// new renderers, with identical placeholder numbering.
//
// One mechanical edit since the capture: #268 deleted ` AND g.index = 0` from
// the Vulkan arm of schedulableBindingSQL, and that exact fragment — nothing
// else — was removed from all 15 statements here. The file is therefore a
// byte-pure pre-refactor capture except for that one condition.
//
// #304 appended 11 statements (lines 16-26) and changed none of the first 15.
// The codec constraint and the GPU pin are new candidacy terms, so the new
// anchors are the only statements that carry them: captured the same way, from
// a `log_statement=all` run of this package's DB suite, filtered to statements
// containing `? $n::text` (the codec gate) or `g.index = $n::int` (the GPU pin).
// Because the terms render only when set and bind after every older parameter,
// the original 15 are still produced byte for byte. The capture ran with the
// readiness gate on (NewStore's default), which is why admissionMatrix has a
// readiness dimension and the two readiness shapes.
//
// Lines 27-30 are the pinned totals probe, captured the same way. totalsQuery
// gained the host/GPU pin (a pinned launch cannot be served by another host),
// so a pinned launch's totals SQL is new; an unpinned one is byte-identical,
// which is why every earlier totals anchor still matches.
//
// Lines 31-33 are #305's codec preference, captured the same way and filtered
// to statements carrying `WITH ORDINALITY`: candidate queries only, since only
// the pick orders (spread; spread with the veto; locality for a managed-home
// launch, which is why admissionMatrix has a managed-home dimension). The key
// renders and binds only when a preference is set, so lines 1-30 are unchanged.
//
// If this fails, the extraction changed what the scheduler asks Postgres. That
// is the failure mode the whole exercise exists to prevent: the divergence class
// here is silent in production (50 burned retries and a spurious capacity error
// on an idle fleet), which is why it is pinned against captured reality rather
// than against a hand-written expectation that could be wrong in the same
// direction as the code.
//
// KNOW WHAT THIS GREEN MEANS. The anchors cover 15 of the 26 configurations in
// the veto × pin × image × policy space — the DB suite never exercised locality
// with a gate, nor veto+image together — and the assertion is one-directional
// (anchors ⊆ generated), so an un-anchored combination fails nothing here. Those
// gaps are closed by construction rather than by capture: gate composition order
// is fixed in the code and independent of configuration, the anchored combos pin
// that order, TestAdmissionArgCountsMatchPlaceholders runs the FULL matrix for
// placeholder density, and TestAdmissionArgValues pins which value lands at
// which index. This test alone is not the proof; those three together are.
func TestAdmissionSQLMatchesPreRefactor(t *testing.T) {
	f, err := os.Open("testdata/admission_sql_pre_refactor.txt")
	if err != nil {
		t.Fatalf("open anchor file: %v", err)
	}
	defer f.Close()

	generated := admissionMatrix()
	index := map[string]map[string]bool{}
	for shape, sqls := range generated {
		index[shape] = map[string]bool{}
		for _, s := range sqls {
			if strings.Contains(s, "host_images hi") && !strings.Contains(s, normSQL(imageCleanupFencePredicate)) {
				t.Fatalf("%s managed-image query omitted the cleanup fence", shape)
			}
			if strings.Contains(s, "host_images hi") && !strings.Contains(s, "FROM host_image_cleanup_attempts a") {
				t.Fatalf("%s managed-image query omitted durable exact-ref cleanup fence", shape)
			}
			if strings.Contains(s, "host_images hi") && !strings.Contains(s, "lf.state = 'removing'") {
				t.Fatalf("%s managed-image query omitted the lazy on-demand digest gate", shape)
			}
			if strings.Contains(s, "host_images hi") && !strings.Contains(s, "hi.updated_at>a.updated_at") {
				t.Fatalf("%s managed-image query omitted verified re-ensure after terminal removal", shape)
			}
			if !strings.Contains(s, normSQL(unrestrictedHostSQL)) {
				t.Fatalf("%s query omitted the RH05 owner restriction", shape)
			}
			if !strings.Contains(s, normSQL(liveHostSQL)) {
				t.Fatalf("%s query omitted the recorded-disconnect gate", shape)
			}
			if !strings.Contains(s, normSQL(consoleAccessHoldSQL)) {
				t.Fatalf("%s query omitted the amendment 18 console-access placement hold", shape)
			}
			if !placementAnchorGate.MatchString(s) {
				t.Fatalf("%s query omitted the app placement predicate", shape)
			}
			// Picks only: an explanation read with it would call a held GPU absent
			// and answer no_host_available.
			if picks := shape == "candidate" || shape == "recheck"; strings.Contains(s, normSQL(teardownHoldSQL)) != picks {
				t.Fatalf("%s query: teardown hold present = %v, want %v", shape, !picks, picks)
			}
			if !strings.Contains(s, "h.config_policy_gate_connection IS NULL") {
				t.Fatalf("%s query omitted the RH05 settings delivery gate", shape)
			}
			// The captured statements predate RH05. Compare every other token
			// while separately requiring the new restriction above.
			index[shape][withoutRH05Restriction(s)] = true
		}
	}

	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 0, 64*1024), 1024*1024)
	seen := map[string]int{}
	for line := 1; sc.Scan(); line++ {
		raw := sc.Text()
		if strings.TrimSpace(raw) == "" {
			continue
		}
		shape, sql, ok := strings.Cut(raw, "\t")
		if !ok {
			t.Fatalf("anchor line %d is not <shape>\\t<sql>", line)
		}
		// RH05 adds an independent settings-delivery gate to every place a
		// reported GPU can be admitted. Keep the historical capture intact and
		// compare it after this single mechanical predicate insertion.
		sql = strings.ReplaceAll(sql,
			"AND h.capacity_detection = 'ok' AND g.reported",
			"AND h.capacity_detection = 'ok' AND h.config_policy_gate_connection IS NULL AND g.reported")
		seen[shape]++
		if index[shape] == nil {
			t.Errorf("anchor line %d names unknown shape %q", line, shape)
			continue
		}
		if !index[shape][normSQL(sql)] {
			t.Errorf("PRE-REFACTOR %s SQL is no longer producible (anchor line %d).\n"+
				"captured: %s\n\nthe renderer now produces, for this shape:\n  %s",
				shape, line, sql, strings.Join(sortedOf(generated[shape]), "\n  "))
		}
	}
	if err := sc.Err(); err != nil {
		t.Fatalf("read anchor file: %v", err)
	}

	// Guard the guard: a truncated anchor file would otherwise make this test
	// pass while proving less than it claims. The counts are the capture's, and
	// they only ever grow — if you re-capture and get fewer, something stopped
	// being exercised by the DB suite and the proof got weaker without saying so.
	want := map[string]int{"candidate": 14, "recheck": 5, "totals": 7, "vetodiag": 3,
		"readinessdiag": 3, "readinesstotals": 1}
	for shape, n := range want {
		if seen[shape] != n {
			t.Errorf("anchor file carries %d %s statements, expected %d — "+
				"the proof changed size; re-read it before trusting a green run", seen[shape], shape, n)
		}
	}
}

// TestAdmissionArgValues pins WHICH VALUE sits at each placeholder.
//
// THE SQL COMPARISON ABOVE CANNOT SEE THIS. Swapping the two `a.add` calls
// inside vetoGate renders byte-identical SQL — the floor still lands at one
// index and the debit at the next — so every anchor still matches while the
// veto compares free VRAM against the debit and debits by the floor. Any pair
// of gates with the same arity has the same blind spot. This test is the half
// of the proof that watches the values.
func TestAdmissionArgValues(t *testing.T) {
	const (
		gpuID = "11111111-1111-1111-1111-111111111111"
		host  = "22222222-2222-2222-2222-222222222222"
		user  = "33333333-3333-3333-3333-333333333333"
		app   = "44444444-4444-4444-4444-444444444444"
		image = "ghcr.io/example/app:1"
	)
	veto := VramAdmission{MinFreeMB: 1024, InflightMB: 512, StalenessSecs: 20}.normalize()
	p := CreateParams{
		UserID: user, AppID: app, NeedEncodeSlots: 2,
		PinHostID: host, AppImage: image,
	}
	c := candidacy{p: p, veto: veto}
	gp := p
	gpu := int32(3)
	gp.PinGPUIndex, gp.RequireCodec = &gpu, "av1"
	gated := candidacy{p: gp, veto: veto}
	gatedReady := candidacy{p: gp, veto: veto, readiness: ReadinessAdmission{StaleSecs: 90}}

	// Every value is distinct, so a swapped pair cannot coincidentally match.
	cases := []struct {
		name string
		args []any
		want []any
	}{
		{
			// slots, stale, floor, debit, then pin, then image.
			name: "candidate/spread",
			args: argsOf(func() (string, []any) { return c.candidateQuery(PolicySpread) }),
			want: []any{int32(2), int32(20), int32(1024), int32(512), host, image},
		},
		{
			// The locality policy inserts its two args after the veto's and
			// before the pin: user id, then the home app id.
			name: "candidate/locality",
			args: argsOf(func() (string, []any) { return c.candidateQuery(PolicyLocality) }),
			want: []any{int32(2), int32(20), int32(1024), int32(512), user, app, host, image},
		},
		{
			// gpu id first here; no pin (the re-check is already keyed on one gpu).
			name: "recheck",
			args: argsOf(func() (string, []any) { return c.recheckQuery(gpuID) }),
			want: []any{gpuID, int32(2), int32(20), int32(1024), int32(512), image},
		},
		{
			// Slots, pin and image: the veto is deliberately absent from the
			// totals check (see totalsQuery).
			name: "totals",
			args: argsOf(func() (string, []any) { return c.totalsQuery() }),
			want: []any{int32(2), host, image},
		},
		{
			// Binds only what the statement references — the debit estimate is
			// applied in Go, not bound here.
			name: "vetodiag",
			args: argsOf(func() (string, []any) { return c.vetoDiagQuery() }),
			want: []any{int32(2), int32(20), host, image},
		},
		// #304: the GPU index rides right after the host pin, the codec last.
		{
			name: "gated/candidate/spread",
			args: argsOf(func() (string, []any) { return gated.candidateQuery(PolicySpread) }),
			want: []any{int32(2), int32(20), int32(1024), int32(512), host, int32(3), image, "av1"},
		},
		{
			name: "gated/candidate/locality",
			args: argsOf(func() (string, []any) { return gated.candidateQuery(PolicyLocality) }),
			want: []any{int32(2), int32(20), int32(1024), int32(512), user, app, host, int32(3), image, "av1"},
		},
		{
			// No pin at all here, GPU or host: the re-check is keyed on one gpu.
			name: "gated/recheck",
			args: argsOf(func() (string, []any) { return gated.recheckQuery(gpuID) }),
			want: []any{gpuID, int32(2), int32(20), int32(1024), int32(512), image, "av1"},
		},
		{
			name: "gated/totals",
			args: argsOf(func() (string, []any) { return gated.totalsQuery() }),
			want: []any{int32(2), host, int32(3), image, "av1"},
		},
		{
			name: "gated/vetodiag",
			args: argsOf(func() (string, []any) { return gated.vetoDiagQuery() }),
			want: []any{int32(2), int32(20), host, int32(3), image, "av1"},
		},
		{
			name: "gated/readinessdiag",
			args: argsOf(func() (string, []any) { return gatedReady.readinessDiagQuery() }),
			want: []any{int32(2), int32(20), int32(1024), int32(512), host, int32(3), image, int32(90), "av1"},
		},
		{
			name: "gated/readinesstotals",
			args: argsOf(func() (string, []any) { return gatedReady.readinessTotalsQuery() }),
			want: []any{int32(2), host, int32(3), image, int32(90), "av1"},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			// The canonical parent app is bound last, leaving every historical
			// gate's placeholder and value stable.
			tc.want = append(tc.want, app)
			if len(tc.args) != len(tc.want) {
				t.Fatalf("bound %d args, want %d\n got: %#v\nwant: %#v",
					len(tc.args), len(tc.want), tc.args, tc.want)
			}
			for i := range tc.want {
				if tc.args[i] != tc.want[i] {
					t.Errorf("$%d = %#v, want %#v", i+1, tc.args[i], tc.want[i])
				}
			}
		})
	}
}

func argsOf(f func() (string, []any)) []any {
	_, args := f()
	return args
}

func sortedOf(in []string) []string {
	out := append([]string(nil), in...)
	sort.Strings(out)
	return out
}

// TestArgsetAllocatesSequentially pins the property the whole file rests on: an
// index is produced by the act of adding a parameter, so it cannot be
// transcribed wrongly.
func TestArgsetAllocatesSequentially(t *testing.T) {
	a := &argset{}
	if got := a.add("first"); got != 1 {
		t.Errorf("first index = %d, want 1 (Postgres placeholders are 1-based)", got)
	}
	if got := a.add(2); got != 2 {
		t.Errorf("second index = %d, want 2", got)
	}
	if got := a.add(nil); got != 3 {
		t.Errorf("third index = %d, want 3", got)
	}
	if got := a.args(); len(got) != 3 || got[0] != "first" || got[1] != 2 {
		t.Errorf("args() = %#v, want the three values in add order", got)
	}
	var zero argset
	if got := zero.add("x"); got != 1 {
		t.Errorf("zero value must be usable: first index = %d, want 1", got)
	}
}

// TestAdmissionArgCountsMatchPlaceholders is the invariant Postgres enforces at
// runtime and that used to be maintained by hand: the number of bound
// parameters must equal the highest placeholder the statement references, with
// no gaps. A bind carrying an unreferenced parameter is rejected outright, and a
// statement referencing an unbound one errors — both of which used to be
// reachable by miscounting.
func TestAdmissionArgCountsMatchPlaceholders(t *testing.T) {
	const (
		gpuID = "11111111-1111-1111-1111-111111111111"
		host  = "22222222-2222-2222-2222-222222222222"
		image = "ghcr.io/example/app:1"
	)
	placeholder := regexp.MustCompile(`\$(\d+)`)

	vetoOn := VramAdmission{MinFreeMB: 1024, InflightMB: 512, StalenessSecs: 20}.normalize()
	vetoOff := VramAdmission{}.normalize()

	for _, veto := range []VramAdmission{vetoOff, vetoOn} {
		for _, pin := range []string{"", host} {
			for _, img := range []string{"", image} {
				for _, cons := range constraintVariants(pin) {
					p := CreateParams{
						UserID: "u", AppID: "a", NeedEncodeSlots: 1,
						PinHostID: pin, AppImage: img,
						PinGPUIndex: cons.gpuPin, RequireCodec: cons.codec,
						CodecPreference: cons.pref,
					}
					c := candidacy{p: p, veto: veto, readiness: ReadinessAdmission{StaleSecs: 60}}

					type q struct {
						name string
						sql  string
						args []any
					}
					var qs []q
					for _, policy := range []PlacementPolicy{PolicySpread, PolicyLocality} {
						sql, args := c.candidateQuery(policy)
						qs = append(qs, q{"candidate/" + policy.String(), sql, args})
					}
					sql, args := c.recheckQuery(gpuID)
					qs = append(qs, q{"recheck", sql, args})
					sql, args = c.totalsQuery()
					qs = append(qs, q{"totals", sql, args})
					sql, args = c.vetoDiagQuery()
					qs = append(qs, q{"vetodiag", sql, args})
					sql, args = c.readinessDiagQuery()
					qs = append(qs, q{"readinessdiag", sql, args})
					sql, args = c.readinessTotalsQuery()
					qs = append(qs, q{"readinesstotals", sql, args})

					for _, tc := range qs {
						used := map[int]bool{}
						max := 0
						for _, m := range placeholder.FindAllStringSubmatch(tc.sql, -1) {
							n := 0
							for _, r := range m[1] {
								n = n*10 + int(r-'0')
							}
							used[n] = true
							if n > max {
								max = n
							}
						}
						desc := tc.name + " veto=" + boolStr(veto.enabled()) +
							" pin=" + boolStr(pin != "") + " image=" + boolStr(img != "") +
							" codec=" + cons.codec + " gpupin=" + boolStr(cons.gpuPin != nil) +
							" pref=" + strings.Join(cons.pref, ",")
						if max != len(tc.args) {
							t.Errorf("%s: highest placeholder $%d but %d args bound", desc, max, len(tc.args))
						}
						for n := 1; n <= max; n++ {
							if !used[n] {
								t.Errorf("%s: $%d is never referenced — Postgres rejects a bind with a gap", desc, n)
							}
						}
					}
				}
			}
		}
	}
}

func boolStr(b bool) string {
	if b {
		return "yes"
	}
	return "no"
}

// #1880: the eviction read carries the teardown hold like a pick, and a claim of
// a parked session carries it in neither pick (it normally starts no new runtime).
func TestTeardownHoldInEvictionAndNotInAClaim(t *testing.T) {
	hold := normSQL(teardownHoldSQL)
	c := candidacy{p: CreateParams{
		UserID: "33333333-3333-3333-3333-333333333333", AppID: "44444444-4444-4444-4444-444444444444",
		NeedEncodeSlots: 1,
	}}
	if sql, _ := c.evictionQuery(); !strings.Contains(normSQL(sql), hold) {
		t.Error("eviction query omitted the teardown hold: a launch would stop a warm Steam for a GPU it cannot use")
	}
	c.p.claim = &parkedClaim{id: "55555555-5555-5555-5555-555555555555"}
	candidate, _ := c.candidateQuery(PolicySpread)
	recheck, _ := c.recheckQuery("11111111-1111-1111-1111-111111111111")
	for shape, sql := range map[string]string{"candidate": candidate, "recheck": recheck} {
		if strings.Contains(normSQL(sql), hold) {
			t.Errorf("%s query of a parked-session claim carries the teardown hold", shape)
		}
	}
}
