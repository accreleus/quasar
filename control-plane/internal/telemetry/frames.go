package telemetry

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"

	"github.com/jackc/pgx/v5"
)

// FramesType is the reserved event type of a client's per-frame records, one row per uploaded
// chunk (control-api.md, POST /v1/sessions/{id}/trace/frames).
const FramesType = "client.frames"

// MaxFrameChunks is how many chunks one session may hold, all its views together.
const MaxFrameChunks = 16

// ErrFramesFull: the session already holds MaxFrameChunks.
var ErrFramesFull = errors.New("telemetry: session holds the most frame chunks it may")

// InTrace is the one rule on which event types a trace read may return; notFramesSQL is its SQL
// twin. Both stores apply it in Events, which every trace, bundle and verdict read goes through.
// Held by TestEveryTraceReadLeavesFramesOut.
func InTrace(eventType string) bool { return eventType != FramesType }

const notFramesSQL = `type <> '` + FramesType + `'`

// FramesInput is one validated chunk. (View, Chunk) is its identity within the session.
type FramesInput struct {
	View     string
	Chunk    int
	TsUnixMs int64
	Payload  json.RawMessage
}

// AppendFrames holds the per-session cap under concurrent uploads by an advisory lock rather than
// the session row's: telemetry must never make a lifecycle write wait.
func (s *postgres) AppendFrames(ctx context.Context, sessionID string, in FramesInput) error {
	return pgx.BeginFunc(ctx, s.pool, func(tx pgx.Tx) error {
		// Its own statement, so the count below sees what the previous holder committed.
		if _, err := tx.Exec(ctx, `SELECT pg_advisory_xact_lock(hashtextextended($1, 0))`,
			FramesType+":"+sessionID); err != nil {
			return fmt.Errorf("lock frame chunks: %w", err)
		}
		var held int
		var dup bool
		if err := tx.QueryRow(ctx, `
			SELECT count(*), COALESCE(bool_or(payload->>'view' = $4 AND payload->>'chunk' = $5), false)
			FROM session_trace_events
			WHERE session_id = $1::uuid AND type = $2 AND source = $3
		`, sessionID, FramesType, SourceBrowser, in.View, fmt.Sprint(in.Chunk)).Scan(&held, &dup); err != nil {
			return fmt.Errorf("count frame chunks: %w", err)
		}
		if dup {
			return nil
		}
		if held >= MaxFrameChunks {
			return ErrFramesFull
		}
		if _, err := tx.Exec(ctx, insertEventSQL,
			sessionID, SourceBrowser, in.TsUnixMs, FramesType, []byte(defaultJSON(in.Payload))); err != nil {
			return fmt.Errorf("insert frame chunk: %w", err)
		}
		return nil
	})
}

func (s *postgres) Frames(ctx context.Context, sessionID string) ([]Event, error) {
	rows, err := s.pool.Query(ctx, `
		SELECT source, ts_unix_ms, type, payload
		FROM session_trace_events
		WHERE session_id = $1::uuid AND type = $2 AND source = $3
		ORDER BY created_at, id
		LIMIT $4
	`, sessionID, FramesType, SourceBrowser, MaxFrameChunks)
	if err != nil {
		return nil, fmt.Errorf("query frame chunks: %w", err)
	}
	return scanEvents(rows, "frame chunk")
}

func (f *Fake) AppendFrames(_ context.Context, sessionID string, in FramesInput) error {
	f.mu.Lock()
	defer f.mu.Unlock()
	held := 0
	for _, e := range f.events[sessionID] {
		if e.Type != FramesType || e.Source != SourceBrowser {
			continue
		}
		held++
		var p struct {
			View  string `json:"view"`
			Chunk int    `json:"chunk"`
		}
		if json.Unmarshal(e.Payload, &p) == nil && p.View == in.View && p.Chunk == in.Chunk {
			return nil
		}
	}
	if held >= MaxFrameChunks {
		return ErrFramesFull
	}
	f.events[sessionID] = append(f.events[sessionID], fakeEvent{
		Event:     Event{Source: SourceBrowser, TsUnixMs: in.TsUnixMs, Type: FramesType, Payload: defaultJSON(in.Payload)},
		createdAt: f.now(),
	})
	return nil
}

func (f *Fake) Frames(_ context.Context, sessionID string) ([]Event, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	var out []Event
	for _, e := range f.events[sessionID] {
		if e.Type == FramesType && e.Source == SourceBrowser {
			out = append(out, e.Event)
		}
	}
	return truncate(out, MaxFrameChunks), nil
}
