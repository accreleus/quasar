package hostcfg

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"sort"
	"strconv"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/accreleus/quasar/control-plane/internal/audit"
)

var (
	ErrJournalNotQuarantined = errors.New("host journal is not quarantined")
	ErrJournalNotRepairable  = errors.New("journal quarantine has no restored history to accept")
	ErrJournalReviewChanged  = errors.New("journal review changed since it was read")
)

// maxJournalReviewEntries is one inventory page. A journal with more unknown
// restart attempts than that is not what a restore leaves; nothing is listed.
const maxJournalReviewEntries = 256

// JournalReviewEntry is one restart-scope entry of the agent's journal that the
// database has no attempt or approval for (control-api.md "Accepting restored
// journal history").
type JournalReviewEntry struct {
	AttemptID       string    `json:"attempt_id"`
	Group           string    `json:"group"`
	Revision        string    `json:"revision"`
	ContentSHA256   string    `json:"content_sha256"`
	Phase           string    `json:"phase"`
	JournalSequence string    `json:"journal_sequence"`
	ReportedAt      time.Time `json:"reported_at"`
}

// JournalReview is what an administrator reviews before accepting. Review names
// the listed set and is null whenever accepting is not possible.
type JournalReview struct {
	State   string               `json:"state"` // pending | complete | quarantined
	Review  *string              `json:"review"`
	Entries []JournalReviewEntry `json:"entries"`
}

// restoredHistoryFinal: phases that hold nothing on the agent and that no later
// journal entry replaces. uncertain keeps its hold (RH05), so it is never one.
func restoredHistoryFinal(phase string) bool {
	return phase == "applied" || phase == "recovered" || phase == "released"
}

// restoredHistoryAccepted reports whether entry is exactly a row accepted as it
// now reads. A changed entry does not match and goes back to review.
func restoredHistoryAccepted(ctx context.Context, tx pgx.Tx, hostID string, entry JournalInventoryEntry) (bool, error) {
	seq, _ := strconv.ParseInt(entry.Sequence, 10, 64)
	revision, _ := strconv.ParseInt(entry.Revision, 10, 64)
	var accepted bool
	err := tx.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_journal_restored_history
		WHERE host_id=$1::uuid AND attempt_id=$2::uuid AND review='accepted'
		AND group_key=$3 AND approved_digest=$4 AND approved_revision=$5
		AND grant_boot=$6 AND grant_connection=$7 AND phase=$8 AND journal_sequence=$9)`,
		hostID, entry.AttemptID, entry.Group, entry.Digest, revision,
		entry.GrantBoot, entry.GrantConnection, entry.Phase, seq).Scan(&accepted)
	return accepted, err
}

// listUnmatchedJournalEntries replaces the host's review list with this
// inventory's unknown entries. The caller holds the host row. Nothing is listed
// when the quarantine has another cause: accepting could not end it.
// A row once accepted is never deleted and keeps accepted_at, whatever its entry
// now reads: knownAcceptedAttemptsSQL requires it in every later inventory.
func listUnmatchedJournalEntries(ctx context.Context, tx pgx.Tx, hostID string, unmatched map[string]JournalInventoryEntry, otherCause bool) error {
	if _, err := tx.Exec(ctx, `DELETE FROM host_journal_restored_history
		WHERE host_id=$1::uuid AND accepted_at IS NULL`, hostID); err != nil {
		return err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_restored_history SET review='unlisted'
		WHERE host_id=$1::uuid AND review='listed'`, hostID); err != nil {
		return err
	}
	if otherCause || len(unmatched) > maxJournalReviewEntries {
		return nil
	}
	for _, entry := range unmatched {
		seq, _ := strconv.ParseInt(entry.Sequence, 10, 64)
		revision, _ := strconv.ParseInt(entry.Revision, 10, 64)
		// An accepted row the journal no longer matches is reviewed again.
		if _, err := tx.Exec(ctx, `INSERT INTO host_journal_restored_history
			(host_id,attempt_id,group_key,approved_digest,approved_revision,grant_boot,grant_connection,phase,journal_sequence)
			VALUES($1::uuid,$2::uuid,$3,$4,$5,$6,$7,$8,$9)
			ON CONFLICT(host_id,attempt_id) DO UPDATE SET group_key=excluded.group_key,
				approved_digest=excluded.approved_digest,approved_revision=excluded.approved_revision,
				grant_boot=excluded.grant_boot,grant_connection=excluded.grant_connection,
				phase=excluded.phase,journal_sequence=excluded.journal_sequence,
				reported_at=now(),review='listed'`,
			hostID, entry.AttemptID, entry.Group, entry.Digest, revision,
			entry.GrantBoot, entry.GrantConnection, entry.Phase, seq); err != nil {
			return err
		}
	}
	return nil
}

func loadJournalReview(ctx context.Context, db idleQueryDB, hostID string) (JournalReview, error) {
	review := JournalReview{Entries: []JournalReviewEntry{}}
	err := db.QueryRow(ctx, `SELECT COALESCE(j.state,'pending') FROM hosts h
		LEFT JOIN host_journal_reconciliation j ON j.host_id=h.id WHERE h.id=$1::uuid`, hostID).Scan(&review.State)
	if errors.Is(err, pgx.ErrNoRows) {
		return review, ErrHostNotFound
	}
	if err != nil {
		return review, err
	}
	rows, err := db.Query(ctx, `SELECT attempt_id::text,group_key,approved_revision,approved_digest,phase,journal_sequence,reported_at,grant_boot,grant_connection
		FROM host_journal_restored_history WHERE host_id=$1::uuid AND review='listed'`, hostID)
	if err != nil {
		return review, err
	}
	defer rows.Close()
	final := true
	// The token covers every field restoredHistoryAccepted later matches, the two
	// grant incarnations included although the review does not serve them.
	grants := map[string]string{}
	for rows.Next() {
		var entry JournalReviewEntry
		var revision, seq int64
		var grantBoot, grantConnection string
		if err := rows.Scan(&entry.AttemptID, &entry.Group, &revision, &entry.ContentSHA256, &entry.Phase, &seq, &entry.ReportedAt, &grantBoot, &grantConnection); err != nil {
			return review, err
		}
		entry.Revision = strconv.FormatInt(revision, 10)
		entry.JournalSequence = strconv.FormatInt(seq, 10)
		grants[entry.AttemptID] = grantBoot + "\x00" + grantConnection
		final = final && restoredHistoryFinal(entry.Phase)
		review.Entries = append(review.Entries, entry)
	}
	if err := rows.Err(); err != nil {
		return review, err
	}
	// Bytewise order, so the token does not depend on the database collation.
	sort.Slice(review.Entries, func(i, j int) bool { return review.Entries[i].AttemptID < review.Entries[j].AttemptID })
	if review.State == "quarantined" && len(review.Entries) > 0 && final {
		var listed []byte
		for _, entry := range review.Entries {
			listed = append(listed, entry.AttemptID+"\x00"+entry.Group+"\x00"+entry.Revision+"\x00"+
				entry.ContentSHA256+"\x00"+entry.Phase+"\x00"+entry.JournalSequence+"\x00"+grants[entry.AttemptID]+"\n"...)
		}
		sum := sha256.Sum256(listed)
		token := hex.EncodeToString(sum[:])
		review.Review = &token
	}
	return review, nil
}

// JournalReview lists the entries the host's last quarantine could not match.
func (s *Store) JournalReview(ctx context.Context, hostID string) (JournalReview, error) {
	// One snapshot: the state and the entries are two reads.
	tx, err := s.pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.RepeatableRead, AccessMode: pgx.ReadOnly})
	if err != nil {
		return JournalReview{}, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	return loadJournalReview(ctx, tx, hostID)
}

// AcceptRestoredJournalHistory records the reviewed entries as history from
// before a database restore and returns the journal gate to the state a
// control-plane boot leaves (pending, owned by no connection), so the live
// connection's next heartbeat, or the next reconnect, runs a complete inventory
// again. That inventory still decides: it writes no attempt for an accepted
// entry and quarantines on anything else it cannot match. No setting, hold or
// attempt changes here. accepted is false for a repeat that wrote nothing.
func (s *Store) AcceptRestoredJournalHistory(ctx context.Context, hostID, review, actor string) (JournalReview, bool, error) {
	tx, err := s.pool.Begin(ctx)
	if err != nil {
		return JournalReview{}, false, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck
	// Lock order: the host row before its children, as the inventory takes it.
	// The id as the database spells it is the audit target.
	err = tx.QueryRow(ctx, `SELECT id::text FROM hosts WHERE id=$1::uuid FOR UPDATE`, hostID).Scan(&hostID)
	if errors.Is(err, pgx.ErrNoRows) {
		return JournalReview{}, false, ErrHostNotFound
	}
	if err != nil {
		return JournalReview{}, false, err
	}
	current, err := loadJournalReview(ctx, tx, hostID)
	if err != nil {
		return current, false, err
	}
	if current.State != "quarantined" {
		var done bool
		if err := tx.QueryRow(ctx, `SELECT EXISTS(SELECT 1 FROM host_journal_restored_history
			WHERE host_id=$1::uuid AND accepted_at IS NOT NULL)`, hostID).Scan(&done); err != nil {
			return current, false, err
		}
		if !done {
			return current, false, ErrJournalNotQuarantined
		}
		return current, false, nil
	}
	if current.Review == nil {
		return current, false, ErrJournalNotRepairable
	}
	if *current.Review != review {
		return current, false, ErrJournalReviewChanged
	}
	ids := make([]string, len(current.Entries))
	for i, entry := range current.Entries {
		ids[i] = entry.AttemptID
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_restored_history SET review='accepted',accepted_at=now(),accepted_by=NULLIF($2,'')::uuid
		WHERE host_id=$1::uuid AND review='listed'`, hostID, actor); err != nil {
		return current, false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_journal_reconciliation SET connection_incarnation=NULL,
		state='pending',completed_at=NULL,continuation_cursor=NULL WHERE host_id=$1::uuid`, hostID); err != nil {
		return current, false, err
	}
	if _, err := tx.Exec(ctx, `UPDATE host_admission_restrictions SET reason='journal_reconciliation'
		WHERE host_id=$1::uuid AND owner_kind='reconciliation'`, hostID); err != nil {
		return current, false, err
	}
	if err := audit.RecordTx(ctx, tx, actor, "host.journal.accept_restored", "host", hostID,
		map[string]any{"acknowledge": "database_restored", "review": review, "attempt_ids": ids}); err != nil {
		return current, false, err
	}
	// What this transaction wrote, not what a later inventory made of it.
	after, err := loadJournalReview(ctx, tx, hostID)
	if err != nil {
		return current, false, err
	}
	if err := tx.Commit(ctx); err != nil {
		return current, false, err
	}
	return after, true, nil
}
