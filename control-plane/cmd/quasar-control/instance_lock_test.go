package main

import (
	"bytes"
	"errors"
	"log/slog"
	"strings"
	"testing"
)

func TestWatchInstanceLockLogsErrorAndCallsExit(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, &slog.HandlerOptions{Level: slog.LevelDebug}))

	lost := make(chan error, 1)
	cause := errors.New("another control plane acquired this database (instance advisory lock)")
	lost <- cause
	close(lost)

	var gotCode int
	called := false
	watchInstanceLock(lost, log, func(code int) {
		called = true
		gotCode = code
	})

	if !called || gotCode != 1 {
		t.Fatalf("expected exit(1), got called=%v code=%d", called, gotCode)
	}
	out := buf.String()
	if !strings.Contains(out, "level=ERROR") {
		t.Fatalf("expected ERROR log line, got %q", out)
	}
	if !strings.Contains(out, cause.Error()) {
		t.Fatalf("expected cause %q in log line, got %q", cause.Error(), out)
	}
}

func TestWatchInstanceLockClosedWithoutErrorDoesNotExit(t *testing.T) {
	var buf bytes.Buffer
	log := slog.New(slog.NewTextHandler(&buf, &slog.HandlerOptions{Level: slog.LevelDebug}))

	lost := make(chan error)
	close(lost)

	called := false
	watchInstanceLock(lost, log, func(int) {
		called = true
	})

	if called {
		t.Fatal("expected exit not to be called when lost channel closes without an error")
	}
	if buf.Len() != 0 {
		t.Fatalf("expected no log output, got %q", buf.String())
	}
}
