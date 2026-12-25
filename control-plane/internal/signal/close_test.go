package signal

import (
	"crypto/tls"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

// The client's frames are still unread when the server closes. A plain Close
// answers them with a reset; the client must see an orderly end instead, on the
// TLS listener as well as on the plain one.
func TestCloseAfterPeerSendsNoReset(t *testing.T) {
	for name, start := range map[string]func(http.Handler) *httptest.Server{
		"plain": httptest.NewServer,
		"tls":   httptest.NewTLSServer,
	} {
		t.Run(name, func(t *testing.T) {
			sent, closed := make(chan struct{}), make(chan struct{})
			srv := start(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				conn, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
				if err != nil {
					t.Errorf("upgrade: %v", err)
					return
				}
				<-sent
				_ = conn.WriteMessage(websocket.CloseMessage, websocket.FormatCloseMessage(wsCloseTakenOver, "x"))
				// Long enough that only the client's close can end the wait below.
				closeAfterPeer(conn, time.Minute)
				close(closed)
			}))
			defer srv.Close()

			dialer := websocket.Dialer{TLSClientConfig: srv.Client().Transport.(*http.Transport).TLSClientConfig}
			conn, _, err := dialer.Dial("ws"+strings.TrimPrefix(srv.URL, "http"), nil)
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

			requireOrderlyClose(t, conn, wsCloseTakenOver)
			// TLS says "no more data" in a record of its own; the TCP socket under it must still be open.
			if tc, ok := conn.NetConn().(*tls.Conn); ok {
				raw := tc.NetConn()
				_ = raw.SetReadDeadline(time.Now().Add(200 * time.Millisecond))
				if n, err := raw.Read(make([]byte, 1)); n != 0 || !errors.Is(err, os.ErrDeadlineExceeded) {
					t.Fatalf("read under TLS = %d, %v; want the server still open", n, err)
				}
			}

			conn.Close()
			select {
			case <-closed:
			case <-time.After(5 * time.Second):
				t.Fatal("server still waits after the client closed")
			}
		})
	}
}

// requireOrderlyClose reads the close frame, then the end of the stream.
func requireOrderlyClose(t *testing.T, conn *websocket.Conn, code int) {
	t.Helper()
	_ = conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, _, err := conn.ReadMessage()
	var ce *websocket.CloseError
	if !errors.As(err, &ce) || ce.Code != code {
		t.Fatalf("close = %v, want code %d", err, code)
	}
	if n, err := conn.NetConn().Read(make([]byte, 1)); n != 0 || err != io.EOF {
		t.Fatalf("read after the close frame = %d, %v; want EOF, not a reset", n, err)
	}
}

// A client that keeps its side open cannot hold the server past the linger.
func TestCloseAfterPeerIsBounded(t *testing.T) {
	closed := make(chan struct{})
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := (&websocket.Upgrader{}).Upgrade(w, r, nil)
		if err != nil {
			t.Errorf("upgrade: %v", err)
			return
		}
		closeAfterPeer(conn, 50*time.Millisecond)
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
	case <-time.After(5 * time.Second):
		t.Fatal("server still waits for a client that never closes")
	}
}
