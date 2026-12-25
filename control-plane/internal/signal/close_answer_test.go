package signal

import (
	"context"
	"io"
	"net"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

const iceFrame = `{"type":"ice","pc":"video","candidate":"still sending"}`

// startFINProxy is a TCP proxy that closes both sides as soon as either one ends, as some
// reverse proxies do with a WebSocket tunnel. It returns its address.
func startFINProxy(t *testing.T, backend string) string {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	must(t, err)
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			client, err := ln.Accept()
			if err != nil {
				return
			}
			server, err := net.Dial("tcp", backend)
			if err != nil {
				client.Close()
				continue
			}
			pipe := func(dst, src net.Conn) {
				_, _ = io.Copy(dst, src)
				client.Close()
				server.Close()
			}
			go pipe(server, client)
			go pipe(client, server)
		}
	}()
	return ln.Addr().String()
}

// displace makes a later attach take the session on the bus, with no second client.
func displace(t *testing.T, relay *agentws.RelayBus, sess session.Session) {
	t.Helper()
	_, err := relay.RegisterSocket(context.Background(), sess.ID, time.Now().Add(time.Hour),
		make(chan agentws.RelayFrame, 1), nil)
	must(t, err)
}

// #1909: behind a proxy that ends the tunnel on the server's FIN, a client that is still sending
// reads its close code, because the FIN waits for its answer. Linux hands over what a client had
// not read before a reset, others drop it, so a send that fails before the answer is the lost code.
func TestCloseCodeSurvivesAProxyThatEndsTheTunnelOnFIN(t *testing.T) {
	pool := testDB(t)
	for name, tc := range map[string]struct {
		code int
		end  func(t *testing.T, relay *agentws.RelayBus, sess session.Session, conn *websocket.Conn)
	}{
		"taken over": {wsCloseTakenOver, func(t *testing.T, relay *agentws.RelayBus, sess session.Session, _ *websocket.Conn) {
			displace(t, relay, sess)
		}},
		"session ended": {wsCloseNotFound, func(_ *testing.T, relay *agentws.RelayBus, sess session.Session, _ *websocket.Conn) {
			relay.Forget(sess.ID)
		}},
		"frame refused": {websocket.CloseUnsupportedData, func(t *testing.T, _ *agentws.RelayBus, _ session.Session, conn *websocket.Conn) {
			writeBrowserFrame(t, conn, `not json`)
		}},
	} {
		t.Run(name, func(t *testing.T) {
			sess, token := seedAssignedSession(t, pool)
			agent := newStampedAgentSender(false)
			srv, relay, _ := newStampedServer(t, pool, agent)
			backend := srv.Listener.Addr().String()
			url := strings.Replace(signalURL(srv, token), backend, startFINProxy(t, backend), 1)
			conn, _, err := websocket.DefaultDialer.Dial(url, nil)
			if err != nil {
				t.Fatalf("dial: %v", err)
			}
			defer conn.Close()
			must(t, relay.Deliver(sess.ID, []byte(probeFrame)))
			readBrowserFrame(t, conn) // registered

			var answered time.Time
			conn.SetCloseHandler(func(code int, _ string) error {
				for range 20 {
					if err := conn.WriteMessage(websocket.TextMessage, []byte(iceFrame)); err != nil {
						t.Errorf("sending before the close answer: %v, want the tunnel still open", err)
						return nil
					}
					time.Sleep(10 * time.Millisecond)
				}
				answered = time.Now()
				return conn.WriteControl(websocket.CloseMessage, websocket.FormatCloseMessage(code, ""), answered.Add(time.Second))
			})
			tc.end(t, relay, sess, conn)

			requireOrderlyClose(t, conn, tc.code)
			if waited := time.Since(answered); waited > closeAnswerWait/2 {
				t.Fatalf("the connection ended %v after the answer, want at once", waited)
			}
			if got := len(agent.frames); got != 0 {
				t.Fatalf("%d frames sent after the close reached the node", got)
			}
		})
	}
}

// A displaced client that never answers and never stops sending is released once the answer
// bound and the linger are over, and its attachment is recorded as ended without waiting for them.
func TestDisplacedSocketThatNeverAnswersIsReleasedAtTheBound(t *testing.T) {
	pool := testDB(t)
	sess, token := seedAssignedSession(t, pool)
	agent := newStampedAgentSender(false)
	srv, relay, h := newStampedServer(t, pool, agent)
	rec := &attachRecorder{}
	h.WithAttachments(rec)
	conn := attach(t, srv, relay, sess, token)
	conn.SetCloseHandler(func(int, string) error { return nil })

	displace(t, relay, sess)
	if code := awaitClose(t, conn); code != wsCloseTakenOver {
		t.Fatalf("close code = %d, want %d", code, wsCloseTakenOver)
	}
	start := time.Now()
	rec.wait(t, 2) // attach, detach
	if held := time.Since(start); held > closeAnswerWait/2 {
		t.Fatalf("the attachment was held for %v after the takeover", held)
	}

	for conn.WriteMessage(websocket.TextMessage, []byte(iceFrame)) == nil {
		if time.Since(start) > closeAnswerWait+closeLinger+3*time.Second {
			t.Fatal("the server still holds a client that never answers")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if held := time.Since(start); held < closeAnswerWait {
		t.Fatalf("the connection ended after %v, before the %v the client has to answer", held, closeAnswerWait)
	}
	if got := len(agent.frames); got != 0 {
		t.Fatalf("%d frames of the displaced socket reached the node", got)
	}
}
