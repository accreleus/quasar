package agentws

import (
	"io"
	"log/slog"
	"testing"
)

func TestRelayPendingSaturationIsExplicit(t *testing.T) {
	bus := NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
	for i := 0; i < relayBufMax; i++ {
		if err := bus.Deliver("session", []byte("ice")); err != nil {
			t.Fatalf("deliver %d: %v", i, err)
		}
	}
	if err := bus.Deliver("session", []byte("overflow")); err == nil {
		t.Fatal("overflow signaling was silently accepted/dropped")
	}
}

func TestRelayRegisteredDeliveryIsLossless(t *testing.T) {
	bus := NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
	ch := make(chan RelayFrame, 1)
	bus.Register("session", ch)
	want := []byte("offer")
	if err := bus.Deliver("session", want); err != nil {
		t.Fatalf("deliver: %v", err)
	}
	if got := (<-ch).Msg; string(got) != string(want) {
		t.Fatalf("got %q want %q", got, want)
	}
}

func TestRelayNormalDualPCPrebrowserBurstDrainsLosslessly(t *testing.T) {
	bus := NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
	const observedDualPCBurst = 68
	for i := 0; i < observedDualPCBurst; i++ {
		if err := bus.Deliver("session", []byte{byte(i)}); err != nil {
			t.Fatalf("prebrowser deliver %d: %v", i, err)
		}
	}
	ch := make(chan RelayFrame, relayBufMax)
	bus.Register("session", ch)
	for i := 0; i < observedDualPCBurst; i++ {
		select {
		case f := <-ch:
			got := f.Msg
			if len(got) != 1 || got[0] != byte(i) {
				t.Fatalf("frame %d: got %v", i, got)
			}
		default:
			t.Fatalf("frame %d was dropped during registration drain", i)
		}
	}
}

func TestRelayCodedErrorWithNoBrowserIsNotFlushedToTheNextAttach(t *testing.T) {
	bus := NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
	coded := `{"type":"error","pc":"video","code":"takeover_rate_limited","message":"x"}`
	plain := `{"type":"error","message":"y"}`
	for _, f := range []string{coded, plain} {
		if err := bus.Deliver("session", []byte(f)); err != nil {
			t.Fatalf("deliver %s: %v", f, err)
		}
	}
	ch := make(chan RelayFrame, relayBufMax)
	bus.Register("session", ch)
	if len(ch) != 1 {
		t.Fatalf("flushed %d frames to the next attach, want only the plain error", len(ch))
	}
	if got := string((<-ch).Msg); got != plain {
		t.Fatalf("flushed %q, want the plain error %q", got, plain)
	}
}

func TestRelayCodedErrorReachesARegisteredBrowser(t *testing.T) {
	bus := NewRelayBus(slog.New(slog.NewTextHandler(io.Discard, nil)))
	ch := make(chan RelayFrame, 1)
	bus.Register("session", ch)
	coded := `{"type":"error","code":"takeover_abandoned","message":"x"}`
	if err := bus.Deliver("session", []byte(coded)); err != nil {
		t.Fatal(err)
	}
	if got := string((<-ch).Msg); got != coded {
		t.Fatalf("got %q", got)
	}
}
