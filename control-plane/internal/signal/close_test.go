package signal

import (
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// The client's frames are still unread when the server closes. A plain Close
// answers them with a reset; the client must see an orderly end instead.
func TestCloseAfterPeerSendsNoReset(t *testing.T) {
	sent, closed := make(chan struct{}), make(chan time.Duration, 1)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
		if err != nil {
			t.Errorf("upgrade: %v", err)
			return
		}
		<-sent
		_ = conn.WriteMessage(websocket.CloseMessage, websocket.FormatCloseMessage(wsCloseTakenOver, "x"))
		start := time.Now()
		closeAfterPeer(conn)
		closed <- time.Since(start)
	}))
	defer srv.Close()

	conn, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	// No close reply: a write after a reset would take the error this test reads.
	conn.SetCloseHandler(func(int, string) error { return nil })
	for range 20 {
		if err := conn.WriteMessage(websocket.TextMessage, []byte(`{"type":"ice"}`)); err != nil {
			t.Fatalf("write: %v", err)
		}
	}
	close(sent)

	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, _, err = conn.ReadMessage()
	var ce *websocket.CloseError
	if !errors.As(err, &ce) || ce.Code != wsCloseTakenOver {
		t.Fatalf("close = %v, want code %d", err, wsCloseTakenOver)
	}
	if n, err := conn.NetConn().Read(make([]byte, 1)); n != 0 || err != io.EOF {
		t.Fatalf("read after the close frame = %d, %v; want EOF, not a reset", n, err)
	}

	// The server lets go as soon as the client does, before the linger is over.
	conn.Close()
	select {
	case d := <-closed:
		if d >= closeLinger {
			t.Fatalf("server waited %v after the client closed", d)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("server never closed")
	}
}

// A client that keeps its side open cannot hold the server past closeLinger.
func TestCloseAfterPeerIsBounded(t *testing.T) {
	closed := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
		if err != nil {
			t.Errorf("upgrade: %v", err)
			return
		}
		closeAfterPeer(conn)
		close(closed)
	}))
	defer srv.Close()
	conn, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
	if err != nil {
		t.Fatalf("dial: %v", err)
	}
	defer conn.Close()
	select {
	case <-closed:
	case <-time.After(closeLinger + 5*time.Second):
		t.Fatal("server still waits for a client that never closes")
	}
}
