package agentws

import (
	"context"
	"errors"
	"testing"
	"time"
)

// Amendment 133, the last mint wins: protocol/signaling-transport-failed.md R1, R1c.

// mint is the time of a session's nth token.
func mint(n int64) time.Time { return time.Unix(n, 0) }

func registerMinted(t *testing.T, bus *RelayBus, n int64, ch chan<- RelayFrame) BrowserSignals {
	t.Helper()
	s, err := bus.RegisterSocket(context.Background(), "s", mint(n), ch, nil)
	if err != nil {
		t.Fatalf("register with token %d: %v", n, err)
	}
	return s
}

func stillCurrent(t *testing.T, bus *RelayBus, s BrowserSignals) {
	t.Helper()
	select {
	case <-s.Displaced:
		t.Fatal("the later-minted socket was displaced")
	default:
	}
	if !bus.Current("s", s.AttachmentID) {
		t.Fatal("the later-minted socket is not current")
	}
}

// The frames buffered before the winner attached, and those after the refusal, are the winner's.
func TestR1cAnEarlierTokenIsRefusedAndTheWinnerKeepsEveryFrame(t *testing.T) {
	bus := quietBus()
	deliver := func(frame string) {
		t.Helper()
		if err := bus.Deliver("s", []byte(frame)); err != nil {
			t.Fatal(err)
		}
	}
	deliver(`{"type":"offer","pc":"video"}`)
	winner, refused := make(chan RelayFrame, 4), make(chan RelayFrame, 4)
	two := registerMinted(t, bus, 2, winner)

	s, err := bus.RegisterSocket(context.Background(), "s", mint(1), refused, nil)
	if !errors.Is(err, ErrLaterMintAttached) || s.AttachmentID != "" {
		t.Fatalf("an earlier token registered as %+v, %v; want ErrLaterMintAttached", s, err)
	}
	stillCurrent(t, bus, two)
	deliver(`{"type":"offer","pc":"audio"}`)
	empty(t, "the refused socket", refused)
	for _, want := range []string{`{"type":"offer","pc":"video"}`, `{"type":"offer","pc":"audio"}`} {
		select {
		case f := <-winner:
			if string(f.Msg) != want {
				t.Fatalf("the winner got %s, want %s", f.Msg, want)
			}
		default:
			t.Fatalf("the winner never got %s", want)
		}
	}
}

// The comparison comes before the wait that aborts a stalled write, so the refusal is immediate.
func TestR1cARefusalNeverAbortsTheCurrentSocketsWrite(t *testing.T) {
	bus := quietBus()
	bus.DisplaceWait = 10 * time.Millisecond
	aborted := false
	two, err := bus.RegisterSocket(context.Background(), "s", mint(2), make(chan RelayFrame, 1), func() { aborted = true })
	if err != nil {
		t.Fatal(err)
	}
	bus.WhileCurrent("s", two.AttachmentID, func() {
		ctx, cancel := context.WithTimeout(context.Background(), time.Second)
		defer cancel()
		_, err = bus.RegisterSocket(ctx, "s", mint(1), make(chan RelayFrame, 1), nil)
	})
	if !errors.Is(err, ErrLaterMintAttached) || aborted {
		t.Fatalf("err=%v aborted=%v; want ErrLaterMintAttached and the write left alone", err, aborted)
	}
	stillCurrent(t, bus, two)
}

// A registration that waits behind a stalled write compares again with the socket that became
// current meanwhile. The lock hands over in arrival order, so token 2, parked first, lands first.
func TestR1cAWaitingRegistrationComparesWithWhoeverLandedMeanwhile(t *testing.T) {
	bus := quietBus()
	zero := registerMinted(t, bus, 0, make(chan RelayFrame, 1))
	type result struct {
		s   BrowserSignals
		err error
	}
	results := map[int64]chan result{1: make(chan result, 1), 2: make(chan result, 1)}
	bus.WhileCurrent("s", zero.AttachmentID, func() {
		for _, n := range []int64{2, 1} {
			go func() {
				s, err := bus.RegisterSocket(context.Background(), "s", mint(n), make(chan RelayFrame, 1), nil)
				results[n] <- result{s, err}
			}()
			time.Sleep(parkBehindAdmit)
		}
	})
	got := map[int64]result{}
	for n, ch := range results {
		select {
		case got[n] = <-ch:
		case <-time.After(3 * time.Second):
			t.Fatalf("the registration with token %d never returned", n)
		}
	}
	if got[2].err != nil || !errors.Is(got[1].err, ErrLaterMintAttached) {
		t.Fatalf("token 2: %v, token 1: %v; want token 2 registered and token 1 refused", got[2].err, got[1].err)
	}
	stillCurrent(t, bus, got[2].s)
}

func TestR1OnlyTheCurrentSocketsTokenIsCompared(t *testing.T) {
	bus := quietBus()
	ch := make(chan RelayFrame, 1)
	registerMinted(t, bus, 2, ch)
	bus.Unregister("s", ch)
	one := registerMinted(t, bus, 1, make(chan RelayFrame, 1))
	stillCurrent(t, bus, one)
}

func TestR1OnEqualMintsTheLaterRegistrationWins(t *testing.T) {
	bus := quietBus()
	first := registerMinted(t, bus, 1, make(chan RelayFrame, 1))
	second := registerMinted(t, bus, 1, make(chan RelayFrame, 1))
	stillCurrent(t, bus, second)
	select {
	case <-first.Displaced:
	default:
		t.Fatal("the earlier registration was not displaced")
	}
}
