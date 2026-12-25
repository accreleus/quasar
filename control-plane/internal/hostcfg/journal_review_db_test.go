package hostcfg

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

const (
	restoredConnection = "00000000-0000-4000-8000-000000001865"
	restoredDigest     = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
)

var restoredSnapshot = map[string]PolicySnapshot{"hardware": {Kind: "verified", Digest: restoredDigest}}

// unknownRestartEntry is a restart-scope journal entry as the agent reports one
// the database never held: accepted after the dump that was restored.
func unknownRestartEntry(hostID string, n int, phase, sequence string) JournalInventoryEntry {
	at := time.Now().UTC()
	entry := JournalInventoryEntry{
		AttemptID: fmt.Sprintf("00000000-0000-4000-8000-0000001865%02d", n), HostID: hostID,
		Group: "hardware", Digest: restoredDigest, Scope: "restart", Phase: phase, Sequence: sequence, Revision: "3",
		GrantBoot: "00000000-0000-4000-8000-0000001865b0", GrantConnection: "00000000-0000-4000-8000-0000001865c0",
	}
	if phase == "applied" {
		entry.VerifiedAt = &at
	}
	return entry
}

// quarantinedByJournal reconciles entries on a fresh host, as a reconnect does.
func quarantinedByJournal(t *testing.T, entries ...JournalInventoryEntry) (*pgxpool.Pool, *Store, string) {
	t.Helper()
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	ctx := context.Background()
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	for i := range entries {
		entries[i].HostID = hostID
	}
	reconcileJournal(t, store, hostID, restoredConnection, entries...)
	return pool, store, hostID
}

func reconcileJournal(t *testing.T, store *Store, hostID, connection string, entries ...JournalInventoryEntry) {
	t.Helper()
	ctx := context.Background()
	if err := store.BeginJournalReconciliation(ctx, hostID, connection); err != nil {
		t.Fatal(err)
	}
	if err := store.CompleteJournalReconciliation(ctx, hostID, connection, entries, restoredSnapshot); err != nil {
		t.Fatal(err)
	}
}

func journalGate(t *testing.T, store *Store, hostID string) string {
	t.Helper()
	gate, err := store.JournalGate(context.Background(), hostID)
	if err != nil {
		t.Fatal(err)
	}
	return gate
}

func countRows(t *testing.T, pool *pgxpool.Pool, query, hostID string) int {
	t.Helper()
	var n int
	if err := pool.QueryRow(context.Background(), query, hostID).Scan(&n); err != nil {
		t.Fatal(err)
	}
	return n
}

const (
	countAttempts     = `SELECT count(*) FROM host_config_attempts WHERE host_id=$1::uuid`
	countAcceptAudits = `SELECT count(*) FROM admin_activity WHERE action='host.journal.accept_restored' AND target_id=$1`
	countAccepted     = `SELECT count(*) FROM host_journal_restored_history WHERE host_id=$1::uuid AND accepted_at IS NOT NULL`
)

// #1865: one applied restart-scope entry with an attempt the restored database
// never held. The host reaches online without an attempt row or a file edit.
func TestRestoredHistoryIsAcceptedOnceAndTheHostComesBack(t *testing.T) {
	entry := unknownRestartEntry("", 1, "applied", "6")
	pool, store, hostID := quarantinedByJournal(t, entry)
	entry.HostID = hostID
	ctx := context.Background()
	if gate := journalGate(t, store, hostID); gate != "quarantined" {
		t.Fatalf("an unknown entry did not quarantine: gate=%s", gate)
	}
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.State != "quarantined" || review.Review == nil || len(review.Entries) != 1 ||
		review.Entries[0].AttemptID != entry.AttemptID || review.Entries[0].Phase != "applied" || review.Entries[0].Revision != "3" {
		t.Fatalf("review=%+v err=%v", review, err)
	}

	if _, accepted, err := store.AcceptRestoredJournalHistory(ctx, hostID, strings.Repeat("0", 64), ""); !errors.Is(err, ErrJournalReviewChanged) || accepted {
		t.Fatalf("a token for another list was accepted: accepted=%v err=%v", accepted, err)
	}
	if n := countRows(t, pool, countAccepted, hostID) + countRows(t, pool, countAcceptAudits, hostID); n != 0 || journalGate(t, store, hostID) != "quarantined" {
		t.Fatalf("a refused accept wrote something: rows=%d", n)
	}

	after, accepted, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, "")
	if err != nil || !accepted || after.State != "pending" || len(after.Entries) != 0 || after.Review != nil {
		t.Fatalf("accept: after=%+v accepted=%v err=%v", after, accepted, err)
	}
	var owner *string
	var reason, status string
	if err := pool.QueryRow(ctx, `SELECT j.connection_incarnation::text,r.reason,h.status FROM host_journal_reconciliation j
		JOIN host_admission_restrictions r ON r.host_id=j.host_id AND r.owner_kind='reconciliation'
		JOIN hosts h ON h.id=j.host_id WHERE j.host_id=$1::uuid`, hostID).Scan(&owner, &reason, &status); err != nil {
		t.Fatal(err)
	}
	// Accepting opens nothing by itself: the hold stays until an inventory completes.
	if owner != nil || reason != "journal_reconciliation" || status != "draining" {
		t.Fatalf("after accept: owner=%v reason=%s status=%s", owner, reason, status)
	}
	repeat, again, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, "")
	if err != nil || again || repeat.State != "pending" {
		t.Fatalf("repeat accept: %+v accepted=%v err=%v", repeat, again, err)
	}
	if n := countRows(t, pool, countAcceptAudits, hostID); n != 1 {
		t.Fatalf("audit rows = %d, want 1", n)
	}

	// The live connection's next heartbeat finds the journal unowned and adopts it.
	if adopted, err := store.AdoptOrphanedJournal(ctx, hostID, restoredConnection); err != nil || !adopted {
		t.Fatalf("adopt: %v %v", adopted, err)
	}
	if err := store.CompleteJournalReconciliation(ctx, hostID, restoredConnection, []JournalInventoryEntry{entry}, restoredSnapshot); err != nil {
		t.Fatal(err)
	}
	if err := pool.QueryRow(ctx, `SELECT status FROM hosts WHERE id=$1::uuid`, hostID).Scan(&status); err != nil {
		t.Fatal(err)
	}
	if gate := journalGate(t, store, hostID); gate != "complete" || status != "online" {
		t.Fatalf("after the next inventory: gate=%s status=%s", gate, status)
	}
	if n := countRows(t, pool, countAttempts, hostID); n != 0 {
		t.Fatalf("the repair wrote %d attempt rows", n)
	}
	// The agent hashes this record into every restart grant's accepted_attempts fact
	// (node-agent policy.rs accepted_attempts_digest).
	want := sha256.Sum256([]byte(entry.AttemptID + "\x00applied\n"))
	if got, err := acceptedAttemptSetDigest(ctx, pool, hostID, "hardware"); err != nil || got != hex.EncodeToString(want[:]) {
		t.Fatalf("accepted set digest = %s err=%v", got, err)
	}

	// A later reconnect and a control-plane restart reconcile the same journal again.
	reconcileJournal(t, store, hostID, "00000000-0000-4000-8000-0000001865a1", entry)
	if _, err := store.StartRH05Boot(ctx); err != nil {
		t.Fatal(err)
	}
	reconcileJournal(t, store, hostID, "00000000-0000-4000-8000-0000001865a2", entry)
	if gate := journalGate(t, store, hostID); gate != "complete" {
		t.Fatalf("accepted history did not survive a restart: gate=%s", gate)
	}

	if _, err := pool.Exec(ctx, `DELETE FROM hosts WHERE id=$1::uuid`, hostID); err != nil {
		t.Fatalf("delete host: %v", err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); !errors.Is(err, ErrHostNotFound) {
		t.Fatalf("accept on a deleted host: %v", err)
	}
}

// The frozen rule (agent-api.md): a journal that omits an accepted record the
// control plane knows stays quarantined. Accepted history is such a record, and
// the accepted_attempts digest keeps counting it.
func TestAcceptedHistoryTheJournalNoLongerHoldsQuarantines(t *testing.T) {
	entry := unknownRestartEntry("", 1, "applied", "6")
	pool, store, hostID := quarantinedByJournal(t, entry)
	ctx := context.Background()
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); err != nil {
		t.Fatal(err)
	}
	// The agent's journal was reset or rolled back: it reports nothing.
	reconcileJournal(t, store, hostID, restoredConnection)
	var status string
	if err := pool.QueryRow(ctx, `SELECT status FROM hosts WHERE id=$1::uuid`, hostID).Scan(&status); err != nil {
		t.Fatal(err)
	}
	if gate := journalGate(t, store, hostID); gate != "quarantined" || status != "draining" {
		t.Fatalf("a journal without the accepted record: gate=%s status=%s, want quarantined and draining", gate, status)
	}
	after, err := store.JournalReview(ctx, hostID)
	if err != nil || after.Review != nil || len(after.Entries) != 0 {
		t.Fatalf("nothing is acceptable here: review=%+v err=%v", after, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); !errors.Is(err, ErrJournalNotRepairable) {
		t.Fatalf("accept on an omitted record: %v", err)
	}
}

// An attempt once accepted is required in every later inventory, also while its
// changed entry awaits review: the agent never prunes a record.
func TestAcceptedHistoryReportedChangedThenOmittedQuarantines(t *testing.T) {
	entry := unknownRestartEntry("", 1, "applied", "6")
	pool, store, hostID := quarantinedByJournal(t, entry)
	entry.HostID = hostID
	ctx := context.Background()
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); err != nil {
		t.Fatal(err)
	}
	changed := entry
	changed.Sequence = "7"
	reconcileJournal(t, store, hostID, "00000000-0000-4000-8000-0000001865a1", changed)
	listed, err := store.JournalReview(ctx, hostID)
	if err != nil || listed.State != "quarantined" || listed.Review == nil || len(listed.Entries) != 1 || listed.Entries[0].JournalSequence != "7" {
		t.Fatalf("a changed accepted entry is not reviewed again: review=%+v err=%v", listed, err)
	}
	// The journal then drops the record.
	reconcileJournal(t, store, hostID, "00000000-0000-4000-8000-0000001865a2")
	var status, reason string
	if err := pool.QueryRow(ctx, `SELECT h.status,r.reason FROM hosts h JOIN host_admission_restrictions r
		ON r.host_id=h.id AND r.owner_kind='reconciliation' WHERE h.id=$1::uuid`, hostID).Scan(&status, &reason); err != nil {
		t.Fatal(err)
	}
	if gate := journalGate(t, store, hostID); gate != "quarantined" || status != "draining" || reason != "journal_quarantine" {
		t.Fatalf("a journal without the once-accepted record: gate=%s status=%s reason=%s", gate, status, reason)
	}
	if n := countRows(t, pool, countAccepted, hostID); n != 1 {
		t.Fatalf("once-accepted rows = %d, want 1", n)
	}
	after, err := store.JournalReview(ctx, hostID)
	if err != nil || after.Review != nil || len(after.Entries) != 0 {
		t.Fatalf("an omitted record is listed: review=%+v err=%v", after, err)
	}
}

// The agent sorts every record of the group bytewise by attempt id
// (node-agent policy.rs accepted_attempts_digest), whichever table holds it here.
func TestAcceptedSetDigestOrdersAttemptsAndAcceptedHistoryTogether(t *testing.T) {
	low := unknownRestartEntry("", 1, "applied", "6")
	high := unknownRestartEntry("", 3, "recovered", "9")
	pool, store, hostID := quarantinedByJournal(t, low, high)
	ctx := context.Background()
	var admin string
	if err := pool.QueryRow(ctx, `INSERT INTO users(email,username,password_hash)
		VALUES('journal-1865@example.test','journal-1865','x') RETURNING id::text`).Scan(&admin); err != nil {
		t.Fatal(err)
	}
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil || len(review.Entries) != 2 {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	// The audit row names the host as the database spells it, whatever the path said.
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, strings.ToUpper(hostID), *review.Review, admin); err != nil {
		t.Fatal(err)
	}
	var acceptedBy, actor *string
	var acceptedRows int
	if err := pool.QueryRow(ctx, `SELECT min(accepted_by::text),count(*) FROM host_journal_restored_history
		WHERE host_id=$1::uuid AND accepted_by=$2::uuid`, hostID, admin).Scan(&acceptedBy, &acceptedRows); err != nil {
		t.Fatal(err)
	}
	if err := pool.QueryRow(ctx, `SELECT actor_user_id::text FROM admin_activity
		WHERE action='host.journal.accept_restored' AND target_id=$1`, hostID).Scan(&actor); err != nil {
		t.Fatal(err)
	}
	if acceptedRows != 2 || actor == nil || *actor != admin {
		t.Fatalf("accepted_by rows=%d audit actor=%v, want 2 and %s", acceptedRows, actor, admin)
	}

	// A started attempt whose id sorts between the two accepted ones.
	between := unknownRestartEntry(hostID, 2, "applied", "5").AttemptID
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_attempts
		(id,host_id,group_key,approved_digest,approved_revision,scope,boot_incarnation,phase,journal_sequence,started_at,terminal_at)
		VALUES($2::uuid,$1::uuid,'hardware',$3,4,'restart',gen_random_uuid(),'applied',5,now(),now())`, hostID, between, restoredDigest); err != nil {
		t.Fatal(err)
	}
	want := sha256.Sum256([]byte(low.AttemptID + "\x00applied\n" + between + "\x00applied\n" + high.AttemptID + "\x00recovered\n"))
	if got, err := acceptedAttemptSetDigest(ctx, pool, hostID, "hardware"); err != nil || got != hex.EncodeToString(want[:]) {
		t.Fatalf("accepted set digest = %s err=%v", got, err)
	}
}

// Acceptance covers the reviewed entries only. Anything else the database has no
// record of still quarantines, as it does on a database that was never restored.
func TestAcceptedHistoryDoesNotCoverAnotherOrAChangedEntry(t *testing.T) {
	first := unknownRestartEntry("", 1, "applied", "6")
	pool, store, hostID := quarantinedByJournal(t, first)
	first.HostID = hostID
	ctx := context.Background()
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, ""); err != nil {
		t.Fatal(err)
	}

	second := unknownRestartEntry(hostID, 2, "recovered", "9")
	reconcileJournal(t, store, hostID, restoredConnection, first, second)
	review, err = store.JournalReview(ctx, hostID)
	if err != nil || review.State != "quarantined" || len(review.Entries) != 1 || review.Entries[0].AttemptID != second.AttemptID {
		t.Fatalf("a second unknown entry: review=%+v err=%v", review, err)
	}

	// The accepted entry reported differently is no longer the reviewed one.
	changed := first
	changed.Sequence = "7"
	reconcileJournal(t, store, hostID, restoredConnection, changed)
	review, err = store.JournalReview(ctx, hostID)
	if err != nil || review.State != "quarantined" || len(review.Entries) != 1 || review.Entries[0].JournalSequence != "7" {
		t.Fatalf("a changed accepted entry: review=%+v err=%v", review, err)
	}
	// The row stays, as its attempt ID is still required; its acceptance does not.
	if n := countRows(t, pool, countAccepted+` AND review='accepted'`, hostID); n != 0 {
		t.Fatalf("a changed entry kept its acceptance: accepted rows=%d", n)
	}
	if n := countRows(t, pool, countAccepted, hostID); n != 1 {
		t.Fatalf("once-accepted rows = %d, want 1", n)
	}
}

// RH05: an uncertain attempt keeps its hold, and an unfinished one may still
// restart the host. Neither is history.
func TestUncertainOrUnfinishedUnknownEntriesAreListedButNotAcceptable(t *testing.T) {
	for _, tc := range []struct{ phase, sequence string }{
		{"uncertain", "8"}, {"accepted", "1"}, {"awaiting_startup", "2"}, {"failed", "4"}, {"recovery_verifying", "5"},
	} {
		t.Run(tc.phase, func(t *testing.T) {
			pool, store, hostID := quarantinedByJournal(t,
				unknownRestartEntry("", 1, "applied", "6"), unknownRestartEntry("", 2, tc.phase, tc.sequence))
			ctx := context.Background()
			review, err := store.JournalReview(ctx, hostID)
			if err != nil || review.State != "quarantined" || len(review.Entries) != 2 || review.Review != nil {
				t.Fatalf("review=%+v err=%v", review, err)
			}
			if _, accepted, err := store.AcceptRestoredJournalHistory(ctx, hostID, strings.Repeat("0", 64), ""); !errors.Is(err, ErrJournalNotRepairable) || accepted {
				t.Fatalf("accepted=%v err=%v", accepted, err)
			}
			if n := countRows(t, pool, countAccepted, hostID); n != 0 || journalGate(t, store, hostID) != "quarantined" {
				t.Fatalf("a refused accept wrote something: accepted rows=%d", n)
			}
		})
	}
}

// A quarantine with a cause accepting cannot end lists nothing.
func TestQuarantineWithAnotherCauseListsNothing(t *testing.T) {
	pool := testPool(t)
	store := NewStore(pool)
	hostID := seedHost(t, pool)
	ctx := context.Background()
	boot, err := store.StartRH05Boot(ctx)
	if err != nil {
		t.Fatal(err)
	}
	// A started attempt the database knows and the journal omits.
	if _, err := pool.Exec(ctx, `INSERT INTO host_config_attempts
		(id,host_id,group_key,approved_digest,approved_revision,scope,boot_incarnation,phase,started_at,terminal_at)
		VALUES($1::uuid,$2::uuid,'hardware',$3,1,'restart',$4::uuid,'applied',now(),now())`,
		newPolicyAttemptID(), hostID, restoredDigest, boot); err != nil {
		t.Fatal(err)
	}
	reconcileJournal(t, store, hostID, restoredConnection, unknownRestartEntry(hostID, 1, "applied", "6"))
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.State != "quarantined" || len(review.Entries) != 0 || review.Review != nil {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	if _, _, err := store.AcceptRestoredJournalHistory(ctx, hostID, strings.Repeat("0", 64), ""); !errors.Is(err, ErrJournalNotRepairable) {
		t.Fatalf("err=%v", err)
	}
}

func TestTwoAdministratorsAcceptingAtOnceWriteOnce(t *testing.T) {
	pool, store, hostID := quarantinedByJournal(t, unknownRestartEntry("", 1, "applied", "6"))
	ctx := context.Background()
	review, err := store.JournalReview(ctx, hostID)
	if err != nil || review.Review == nil {
		t.Fatalf("review=%+v err=%v", review, err)
	}
	var wg sync.WaitGroup
	results := make([]bool, 2)
	errs := make([]error, 2)
	for i := range results {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_, results[i], errs[i] = store.AcceptRestoredJournalHistory(ctx, hostID, *review.Review, "")
		}()
	}
	wg.Wait()
	if errs[0] != nil || errs[1] != nil || results[0] == results[1] {
		t.Fatalf("accepted=%v errs=%v, want one writer and one repeat", results, errs)
	}
	if n := countRows(t, pool, countAcceptAudits, hostID); n != 1 {
		t.Fatalf("audit rows = %d, want 1", n)
	}
}

func TestJournalReviewEndpoints(t *testing.T) {
	pool, store, hostID := quarantinedByJournal(t, unknownRestartEntry("", 1, "applied", "6"))
	mux := http.NewServeMux()
	pass := func(next http.Handler) http.Handler { return next }
	NewHandler(store, &releaseDispatcher{}, nil, &fakeAuditor{}).Register(mux, pass, pass)
	call := func(method, host, suffix, body string) *httptest.ResponseRecorder {
		w := httptest.NewRecorder()
		mux.ServeHTTP(w, httptest.NewRequest(method, "/v1/admin/hosts/"+host+"/journal-review"+suffix, strings.NewReader(body)))
		return w
	}
	const unknownHost = "00000000-0000-4000-8000-0000001865ff"
	var review JournalReview
	if w := call(http.MethodGet, hostID, "", ""); w.Code != http.StatusOK || json.Unmarshal(w.Body.Bytes(), &review) != nil || review.Review == nil || len(review.Entries) != 1 {
		t.Fatalf("get: %d %s", w.Code, w.Body.String())
	}
	if w := call(http.MethodGet, "not-a-uuid", "", ""); w.Code != http.StatusBadRequest {
		t.Fatalf("malformed host id: %d", w.Code)
	}
	if w := call(http.MethodGet, unknownHost, "", ""); w.Code != http.StatusNotFound {
		t.Fatalf("unknown host: %d", w.Code)
	}
	ack := `{"acknowledge":"database_restored","review":"` + *review.Review + `"}`
	other := `{"acknowledge":"database_restored","review":"` + strings.Repeat("0", 64) + `"}`
	for _, body := range []string{``, `{}`, `{"acknowledge":"database_restored"}`, `{"acknowledge":"yes","review":"` + *review.Review + `"}`,
		`{"acknowledge":"database_restored","review":"short"}`, ack[:len(ack)-1] + `,"x":1}`, ack + `{}`} {
		if w := call(http.MethodPost, hostID, "/accept-restored", body); w.Code != http.StatusBadRequest {
			t.Fatalf("body %q: %d %s, want 400", body, w.Code, w.Body.String())
		}
	}
	if w := call(http.MethodPost, unknownHost, "/accept-restored", ack); w.Code != http.StatusNotFound {
		t.Fatalf("unknown host: %d", w.Code)
	}
	if w := call(http.MethodPost, hostID, "/accept-restored", other); w.Code != http.StatusConflict || !strings.Contains(w.Body.String(), "journal_review_changed") {
		t.Fatalf("stale token: %d %s", w.Code, w.Body.String())
	}
	if n := countRows(t, pool, countAccepted, hostID); n != 0 {
		t.Fatalf("a refused request accepted %d rows", n)
	}
	var after JournalReview
	if w := call(http.MethodPost, hostID, "/accept-restored", ack); w.Code != http.StatusOK || json.Unmarshal(w.Body.Bytes(), &after) != nil || after.State != "pending" || len(after.Entries) != 0 {
		t.Fatalf("accept: %d %s", w.Code, w.Body.String())
	}
	if w := call(http.MethodPost, hostID, "/accept-restored", ack); w.Code != http.StatusOK {
		t.Fatalf("repeat: %d %s", w.Code, w.Body.String())
	}

	// A host that was never held has nothing to accept.
	healthy := ""
	if err := pool.QueryRow(context.Background(), `INSERT INTO hosts (node_name, status) VALUES ('h2', 'online') RETURNING id::text`).Scan(&healthy); err != nil {
		t.Fatal(err)
	}
	if w := call(http.MethodPost, healthy, "/accept-restored", ack); w.Code != http.StatusConflict || !strings.Contains(w.Body.String(), "journal_not_quarantined") {
		t.Fatalf("never quarantined: %d %s", w.Code, w.Body.String())
	}
}
