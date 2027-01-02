package telemetry

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"testing"
	"time"
)

func frameChunk(view string, chunk int) FramesInput {
	return FramesInput{View: view, Chunk: chunk, TsUnixMs: 1000,
		Payload: json.RawMessage(fmt.Sprintf(`{"view":%q,"chunk":%d}`, view, chunk))}
}

// eachStore runs one test against the Fake and, with a database, the Postgres adapter: the pair
// must agree.
func eachStore(t *testing.T, run func(t *testing.T, s Store, sessionID string)) {
	t.Run("fake", func(t *testing.T) { run(t, NewFake(), "s1") })
	t.Run("postgres", func(t *testing.T) {
		pool := testDB(t)
		run(t, Postgres(pool), seedSession(t, pool, "running", time.Time{}))
	})
}

func TestEveryTraceReadLeavesFramesOut(t *testing.T) {
	eachStore(t, func(t *testing.T, s Store, sid string) {
		ctx := context.Background()
		if err := s.AppendFrames(ctx, sid, frameChunk("a", 0)); err != nil {
			t.Fatal(err)
		}
		if err := s.AppendEvent(ctx, sid, SourceBrowser, EventInput{TsUnixMs: 1000, Type: "playout.changed"}); err != nil {
			t.Fatal(err)
		}
		reads := map[string]func() ([]Event, error){
			"events":       func() ([]Event, error) { return s.Events(ctx, sid, Range{}, Filter{}) },
			"events named": func() ([]Event, error) { return s.Events(ctx, sid, Range{}, Filter{Types: []string{FramesType}}) },
			"window": func() ([]Event, error) {
				w, err := s.Window(ctx, sid, Range{}, Filter{})
				return w.Events, err
			},
			"window named": func() ([]Event, error) {
				w, err := s.Window(ctx, sid, Range{}, Filter{Types: []string{FramesType, "playout.changed"}})
				return w.Events, err
			},
			"captures": func() ([]Event, error) { return s.Captures(ctx, sid) },
		}
		want := map[string]int{"events": 1, "events named": 0, "window": 1, "window named": 1, "captures": 0}
		for name, read := range reads {
			got, err := read()
			if err != nil {
				t.Fatalf("%s: %v", name, err)
			}
			if len(got) != want[name] {
				t.Errorf("%s: %d events, want %d", name, len(got), want[name])
			}
			for _, e := range got {
				if !InTrace(e.Type) {
					t.Errorf("%s returned a %s row", name, e.Type)
				}
			}
		}
		frames, err := s.Frames(ctx, sid)
		if err != nil || len(frames) != 1 || frames[0].Type != FramesType {
			t.Fatalf("Frames = %+v, %v; want the one chunk", frames, err)
		}
	})
}

func TestAppendFramesIsIdempotentAndCapped(t *testing.T) {
	eachStore(t, func(t *testing.T, s Store, sid string) {
		ctx := context.Background()
		// Two views share the one cap.
		for i := 0; i < MaxFrameChunks; i++ {
			if err := s.AppendFrames(ctx, sid, frameChunk([]string{"a", "b"}[i%2], i/2)); err != nil {
				t.Fatalf("chunk %d: %v", i, err)
			}
		}
		if err := s.AppendFrames(ctx, sid, frameChunk("a", 0)); err != nil {
			t.Errorf("a chunk already held, at the cap: %v, want nil", err)
		}
		if err := s.AppendFrames(ctx, sid, frameChunk("c", 0)); !errors.Is(err, ErrFramesFull) {
			t.Errorf("a new chunk past the cap: %v, want ErrFramesFull", err)
		}
		if got, _ := s.Frames(ctx, sid); len(got) != MaxFrameChunks {
			t.Errorf("held %d chunks, want %d", len(got), MaxFrameChunks)
		}
	})
}

// Every upload races for the last places: exactly the cap is stored, and a chunk sent twice at once
// is stored once.
func TestAppendFramesHoldsTheCapUnderConcurrentPosts(t *testing.T) {
	eachStore(t, func(t *testing.T, s Store, sid string) {
		ctx := context.Background()
		const posts = 3 * MaxFrameChunks
		errs := make([]error, posts)
		var wg sync.WaitGroup
		start := make(chan struct{})
		for i := range posts {
			wg.Add(1)
			go func() {
				defer wg.Done()
				<-start
				errs[i] = s.AppendFrames(ctx, sid, frameChunk("a", i/2))
			}()
		}
		close(start)
		wg.Wait()
		for i, err := range errs {
			if err != nil && !errors.Is(err, ErrFramesFull) {
				t.Errorf("post %d: %v", i, err)
			}
		}
		got, err := s.Frames(ctx, sid)
		if err != nil {
			t.Fatal(err)
		}
		if len(got) != MaxFrameChunks {
			t.Errorf("held %d chunks, want %d", len(got), MaxFrameChunks)
		}
		seen := map[string]bool{}
		for _, e := range got {
			if seen[string(e.Payload)] {
				t.Errorf("chunk stored twice: %s", e.Payload)
			}
			seen[string(e.Payload)] = true
		}
	})
}

// The read is capped at MaxFrameChunks rows, so count the table itself.
func TestAppendFramesStoresNoRowPastTheCap(t *testing.T) {
	pool := testDB(t)
	s := Postgres(pool)
	sid := seedSession(t, pool, "running", time.Time{})
	var wg sync.WaitGroup
	for i := range 3 * MaxFrameChunks {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_ = s.AppendFrames(context.Background(), sid, frameChunk("a", i))
		}()
	}
	wg.Wait()
	if n := countRows(t, pool, "session_trace_events", sid); n != MaxFrameChunks {
		t.Fatalf("%d rows, want %d", n, MaxFrameChunks)
	}
}

func TestFramesAgeOutWithTheOtherEvents(t *testing.T) {
	pool := testDB(t)
	s := Postgres(pool)
	ctx := context.Background()
	old := time.Now().Add(-48 * time.Hour)
	sid := seedSession(t, pool, "stopped", old)
	if err := s.AppendFrames(ctx, sid, frameChunk("a", 0)); err != nil {
		t.Fatal(err)
	}
	backdate(t, pool, sid, old)
	if _, err := s.Retain(ctx, Policy{}); err != nil {
		t.Fatal(err)
	}
	if n := countRows(t, pool, "session_trace_events", sid); n != 0 {
		t.Fatalf("%d frame chunks survived the post-mortem sweep", n)
	}
}
