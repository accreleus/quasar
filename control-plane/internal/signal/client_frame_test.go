package signal

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/gorilla/websocket"
	"github.com/jackc/pgx/v5/pgxpool"

	"github.com/accreleus/quasar/control-plane/internal/agentws"
	"github.com/accreleus/quasar/control-plane/internal/origins"
	"github.com/accreleus/quasar/control-plane/internal/session"
)

// A browser-shaped answer (video and the data channel) in three parts, so a
// test can put a line at session level or in either m-section.
var (
	sdpSession = sdpLines(
		"v=0",
		"o=- 4611731400430051336 2 IN IP4 127.0.0.1",
		"s=-",
		"t=0 0",
		"a=group:BUNDLE video0 application1",
		"a=extmap-allow-mixed",
		"a=msid-semantic: WMS",
	)
	sdpVideo = sdpLines(
		"m=video 9 UDP/TLS/RTP/SAVPF 96",
		"c=IN IP4 0.0.0.0",
		"a=rtcp:9 IN IP4 0.0.0.0",
		"a=ice-ufrag:Ab3d",
		"a=ice-pwd:0123456789abcdefghijklmn",
		"a=ice-options:trickle",
		"a=fingerprint:sha-256 "+sdpFingerprint,
		"a=setup:active",
		"a=mid:video0",
		"a=extmap:1 http://www.ietf.org/id/draft-holmer-rmcat-transport-wide-cc-extensions-01",
		"a=recvonly",
		"a=rtcp-mux",
		"a=rtcp-rsize",
		"a=rtpmap:96 H264/90000",
		"a=rtcp-fb:96 nack pli",
		"a=rtcp-fb:96 transport-cc",
		"a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f",
	)
	sdpData = sdpLines(
		"m=application 9 UDP/DTLS/SCTP webrtc-datachannel",
		"c=IN IP4 0.0.0.0",
		"a=ice-ufrag:Ab3d",
		"a=ice-pwd:0123456789abcdefghijklmn",
		"a=ice-options:trickle",
		"a=fingerprint:sha-256 "+sdpFingerprint,
		"a=setup:active",
		"a=mid:application1",
		"a=sctp-port:5000",
		"a=max-message-size:262144",
	)
	browserAnswerSDP = sdpSession + sdpVideo + sdpData
)

const (
	sdpFingerprint = "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF"
	// Any value does: a frame is refused for holding the name at all.
	unsupportedLine = "a=key-mgmt:unused\r\n"
)

func sdpLines(lines ...string) string { return strings.Join(lines, "\r\n") + "\r\n" }

// answerFrame is the answer a client sends, with sdp JSON-encoded as it is.
func answerFrame(t *testing.T, pc, sdp string) string {
	t.Helper()
	frame, err := json.Marshal(map[string]any{
		"type": "answer", "pc": pc, "offer_seq": 1, "accepts": []string{"transport_failed"}, "sdp": sdp,
	})
	if err != nil {
		t.Fatalf("marshal answer: %v", err)
	}
	return string(frame)
}

func TestClientFramesTheRelayPasses(t *testing.T) {
	frames := map[string]string{
		"browser answer, video":                answerFrame(t, "video", browserAnswerSDP),
		"browser answer, audio":                answerFrame(t, "audio", browserAnswerSDP),
		"answer with bare LF line ends":        answerFrame(t, "video", strings.ReplaceAll(browserAnswerSDP, "\r\n", "\n")),
		"answer with no pc":                    `{"type":"answer","sdp":"v=0\r\n"}`,
		"answer with members from the future":  `{"type":"answer","pc":"video","later":{"sdp":1,"type":[1,2]},"sdp":"v=0\r\n"}`,
		"attribute names close to it":          answerFrame(t, "video", sdpSession+"a=key:mgmt\r\na=keymgmt:1\r\na=key_mgmt:1\r\na=mgmt-key:1\r\n"+sdpVideo),
		"blanks around the sdp member's colon": `{"type":"answer","sdp" : "v=0\r\n"}`,
		"ice candidate":                        `{"type":"ice","pc":"video","candidate":{"candidate":"candidate:1 1 udp 2122260223 192.0.2.1 50000 typ host","sdpMid":"video0","sdpMLineIndex":0}}`,
		"ice candidate, end of candidates":     `{"type":"ice","pc":"audio","candidate":{"candidate":"","sdpMid":null,"sdpMLineIndex":null}}`,
		"restart_ice":                          `{"type":"restart_ice","pc":"audio"}`,
		"bye":                                  `{"type":"bye"}`,
		"error":                                `{"type":"error","message":"negotiation failed"}`,
		"number too large to parse":            `{"type":"ice","pc":"video","offer_seq":1e999,"candidate":{"candidate":""}}`,
		"empty object":                         `{}`,
		"not an object":                        `["answer",{"sdp":1,"sdp":2}]`,
		"scalar":                               `null`,
	}
	for name, frame := range frames {
		t.Run(name, func(t *testing.T) {
			if code, _, err := validateBrowserFrame(websocket.TextMessage, []byte(frame)); err != nil || code != 0 {
				t.Fatalf("validateBrowserFrame() = (%d, %v), want the frame passed", code, err)
			}
		})
	}
}

func TestClientFramesTheRelayRefuses(t *testing.T) {
	bareLF := func(sdp string) string { return strings.ReplaceAll(sdp, "\r\n", "\n") }
	bareCR := func(sdp string) string { return strings.ReplaceAll(sdp, "\r\n", "\r") }
	withLine := func(line string) string { return sdpSession + sdpVideo + line + sdpData }
	tests := []struct {
		name  string
		frame string
		want  *frameRefusal
	}{
		{"unsupported attribute, session level", answerFrame(t, "video", sdpSession+unsupportedLine+sdpVideo+sdpData), refusedSDPAttribute},
		{"unsupported attribute, first media section", answerFrame(t, "video", withLine(unsupportedLine)), refusedSDPAttribute},
		{"unsupported attribute, data channel media section", answerFrame(t, "video", browserAnswerSDP+unsupportedLine), refusedSDPAttribute},
		{"unsupported attribute, audio pc", answerFrame(t, "audio", withLine(unsupportedLine)), refusedSDPAttribute},
		{"unsupported attribute, first line", answerFrame(t, "video", unsupportedLine+browserAnswerSDP), refusedSDPAttribute},
		{"unsupported attribute, last line unterminated", answerFrame(t, "video", browserAnswerSDP+"a=key-mgmt:unused"), refusedSDPAttribute},
		{"unsupported attribute, no value", answerFrame(t, "video", withLine("a=key-mgmt\r\n")), refusedSDPAttribute},
		{"unsupported attribute, empty value", answerFrame(t, "video", withLine("a=key-mgmt:\r\n")), refusedSDPAttribute},
		{"upper case", answerFrame(t, "video", withLine("A=KEY-MGMT:unused\r\n")), refusedSDPAttribute},
		{"mixed case", answerFrame(t, "video", withLine("a=Key-MgMt:unused\r\n")), refusedSDPAttribute},
		{"leading spaces", answerFrame(t, "video", withLine("   a=key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"leading tab", answerFrame(t, "video", withLine("\ta=key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"leading form feed and vertical tab", answerFrame(t, "video", withLine("\f\va=key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"blanks before the name", answerFrame(t, "video", withLine("a= \tkey-mgmt:unused\r\n")), refusedSDPAttribute},
		{"blanks around the equals sign and the colon", answerFrame(t, "video", withLine("a = key-mgmt : unused\r\n")), refusedSDPAttribute},
		{"bare LF line ends", answerFrame(t, "video", bareLF(withLine(unsupportedLine))), refusedSDPAttribute},
		{"bare CR line ends", answerFrame(t, "video", bareCR(withLine(unsupportedLine))), refusedSDPAttribute},
		{"after a bare CR inside a line", answerFrame(t, "video", withLine("a=mid:x\ra=key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"blanks before the line and the name", answerFrame(t, "video", withLine(" a=  key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"inside another attribute's value", answerFrame(t, "video", withLine("a=tool:key-mgmt\r\n")), refusedSDPAttribute},
		{"inside a longer attribute name", answerFrame(t, "video", withLine("a=x-key-mgmt-x:1\r\n")), refusedSDPAttribute},
		{"on a line that is not an attribute", answerFrame(t, "video", withLine("i=key-mgmt\r\n")), refusedSDPAttribute},
		{"blank lines before it", answerFrame(t, "video", withLine("\r\n\r\n\n"+unsupportedLine)), refusedSDPAttribute},
		{"name ended by a NUL", answerFrame(t, "video", withLine("a=key-mgmt\x00tail:unused\r\n")), refusedSDPAttribute},
		{"line started by a NUL", answerFrame(t, "video", withLine("a=mid:x\x00a=key-mgmt:unused\r\n")), refusedSDPAttribute},
		{"JSON escape of the a", `{"type":"answer","sdp":"v=0\r\n\u0061=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"JSON escape of the equals sign", `{"type":"answer","sdp":"v=0\r\na\u003dkey-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"JSON escape of the k", `{"type":"answer","sdp":"v=0\r\na=\u006bey-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"JSON escapes, upper-case hex and name", `{"type":"answer","sdp":"v=0\r\n\u0041\u003D\u004BEY\u002DMGMT\u003Aunused\r\n"}`, refusedSDPAttribute},
		{"JSON escape of the line end", `{"type":"answer","sdp":"v=0\u000aa=key-mgmt:unused\u000d"}`, refusedSDPAttribute},
		{"JSON escaped slash in the value", `{"type":"answer","sdp":"v=0\r\na=key-mgmt:un\/used\r\n"}`, refusedSDPAttribute},
		{"JSON escape in the member name", `{"type":"answer","s\u0064p":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"member name in another case", `{"type":"answer","SDP":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"whitespace around the member", "{ \"type\" : \"answer\" ,\n\t\"sdp\" :\t\"a=key-mgmt:unused\" }", refusedSDPAttribute},
		{"client offer", `{"type":"offer","pc":"video","sdp":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"sdp on a message that takes none", `{"type":"ice","candidate":{"candidate":""},"sdp":"a=key-mgmt:unused"}`, refusedSDPAttribute},
		{"sdp with no type", `{"sdp":"a=key-mgmt:unused"}`, refusedSDPAttribute},
		{"answer to the host, another type to the relay", `{"type":"answer","Type":"ice","sdp":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"another type to the host, answer to the relay", `{"type":"ice","Type":"answer","sdp":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"in a member that is not sdp", `{"type":"error","message":"a=key-mgmt:unused"}`, refusedSDPAttribute},
		{"in a nested member", `{"type":"answer","description":{"type":"answer","sdp":"v=0\r\na=key-mgmt:unused\r\n"},"sdp":"v=0\r\n"}`, refusedSDPAttribute},
		{"in a member name", `{"type":"bye","a=key-mgmt":1}`, refusedSDPAttribute},
		{"in a frame that is not an object", `[{"type":"answer","sdp":"a=key-mgmt:unused"}]`, refusedSDPAttribute},
		{"in an answer written as an array", `["answer","v=0\r\na=key-mgmt:unused\r\n","video"]`, refusedSDPAttribute},
		{"in a bare string", `"a=key-mgmt:unused"`, refusedSDPAttribute},

		{"repeated sdp, clean copy first", `{"type":"answer","sdp":"v=0\r\n","sdp":"v=0\r\na=key-mgmt:unused\r\n"}`, refusedSDPAttribute},
		{"repeated sdp, clean copy last", `{"type":"answer","sdp":"v=0\r\na=key-mgmt:unused\r\n","sdp":"v=0\r\n"}`, refusedSDPAttribute},
		{"repeated sdp, both clean", `{"type":"answer","sdp":"v=0\r\n","sdp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated sdp, second name escaped", `{"type":"answer","sdp":"v=0\r\n","\u0073dp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated sdp, second name in another case", `{"type":"answer","sdp":"v=0\r\n","Sdp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated type", `{"type":"ice","type":"answer","sdp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated type, second name in another case", `{"type":"restart_ice","Type":"answer","sdp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated pc", `{"type":"answer","pc":"video","pc":"audio","sdp":"v=0\r\n"}`, refusedRepeatedMember},
		{"repeated member the relay does not read", `{"type":"bye","later":1,"later":2}`, refusedRepeatedMember},

		{"sdp null", `{"type":"answer","sdp":null}`, refusedSDPNotString},
		{"sdp number", `{"type":"answer","sdp":0}`, refusedSDPNotString},
		{"sdp bool", `{"type":"answer","sdp":true}`, refusedSDPNotString},
		{"sdp array", `{"type":"answer","sdp":["v=0\r\n"]}`, refusedSDPNotString},
		{"sdp object", `{"type":"answer","sdp":{"type":"answer","sdp":"v=0\r\n"}}`, refusedSDPNotString},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			code, detail, err := validateBrowserFrame(websocket.TextMessage, []byte(tc.frame))
			if !errors.Is(err, tc.want) {
				t.Fatalf("validateBrowserFrame() error = %v, want %q", err, tc.want.reason)
			}
			if code != websocket.CloseUnsupportedData || detail != tc.want.detail {
				t.Fatalf("close = (%d, %q), want (%d, %q)", code, detail, websocket.CloseUnsupportedData, tc.want.detail)
			}
		})
	}
}

// lockedBuffer collects the handler's log while the test reads it.
type lockedBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *lockedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

// line waits for a log line holding want and returns it.
func (b *lockedBuffer) line(t *testing.T, want string) string {
	t.Helper()
	for deadline := time.Now().Add(3 * time.Second); time.Now().Before(deadline); time.Sleep(5 * time.Millisecond) {
		b.mu.Lock()
		logged := b.buf.String()
		b.mu.Unlock()
		for _, line := range strings.Split(logged, "\n") {
			if strings.Contains(line, want) {
				return line
			}
		}
	}
	t.Fatalf("no log line holding %q", want)
	return ""
}

func newLoggedServer(t *testing.T, pool *pgxpool.Pool) (*httptest.Server, *agentws.RelayBus, *fakeAgentSender, *lockedBuffer) {
	t.Helper()
	relay := agentws.NewRelayBus(discardLog())
	logs := &lockedBuffer{}
	h := NewHandler(session.NewStore(pool), agentws.NewRegistry(discardLog()), relay,
		slog.New(slog.NewTextHandler(logs, nil)), origins.NewResolver("", false, nil, discardLog()))
	agent := newFakeAgentSender()
	h.registry = agent
	srv := httptest.NewServer(h)
	t.Cleanup(srv.Close)
	return srv, relay, agent, logs
}

// offerTo delivers the host's offer for pc and reads it on conn.
func offerTo(t *testing.T, relay *agentws.RelayBus, conn *websocket.Conn, sess session.Session, pc string) {
	t.Helper()
	offer := `{"type":"offer","pc":"` + pc + `","sdp":"v=0\r\n"}`
	if err := relay.Deliver(sess.ID, []byte(offer)); err != nil {
		t.Fatalf("deliver offer: %v", err)
	}
	if got := readBrowserFrame(t, conn); got != offer {
		t.Fatalf("client read %s, want the offer", got)
	}
}

// expectRefused asserts conn was closed for want, that the log names the
// session and its user and none of the frame, and that the node got nothing.
func expectRefused(t *testing.T, pool *pgxpool.Pool, conn *websocket.Conn, agent *fakeAgentSender, logs *lockedBuffer, sess session.Session, want *frameRefusal) {
	t.Helper()
	conn.SetReadDeadline(time.Now().Add(5 * time.Second))
	var closed *websocket.CloseError
	for closed == nil {
		if _, _, err := conn.ReadMessage(); err != nil && !errors.As(err, &closed) {
			t.Fatalf("socket ended without a close frame: %v", err)
		}
	}
	if closed.Code != websocket.CloseUnsupportedData || closed.Text != want.detail {
		t.Fatalf("close = (%d, %q), want (%d, %q)", closed.Code, closed.Text, websocket.CloseUnsupportedData, want.detail)
	}
	// The line is logged once the pump has dropped the frame, so nothing can follow it.
	line := logs.line(t, "token=signal-frame-refused")
	for _, field := range []string{"reason=" + want.reason, "session_id=" + sess.ID, "user_id=" + sess.UserID} {
		if !strings.Contains(line, field) {
			t.Fatalf("log line %q lacks %q", line, field)
		}
	}
	if strings.Contains(strings.ToLower(line), "key-mgmt") || strings.Contains(line, "v=0") {
		t.Fatalf("log line carries the frame: %q", line)
	}
	agent.nothingElse(t)
	if _, err := session.NewStore(pool).MintSignalingToken(context.Background(), sess.ID, ""); err != nil {
		t.Fatalf("the session no longer takes an attach after the refusal: %v", err)
	}
}

// Each way a client comes to send SDP through the relay is refused the same:
// closed with the validation code, logged, and nothing sent to the node.
func TestClientSDPWithUnsupportedAttributeIsRefusedOnEveryRoute(t *testing.T) {
	pool := testDB(t)
	unsupported := func(pc string) string {
		return answerFrame(t, pc, sdpSession+sdpVideo+unsupportedLine+sdpData)
	}

	t.Run("first answer, video", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		offerTo(t, relay, conn, sess, "video")
		writeBrowserFrame(t, conn, unsupported("video"))
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPAttribute)
	})

	t.Run("first answer, audio", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		offerTo(t, relay, conn, sess, "video")
		offerTo(t, relay, conn, sess, "audio")
		video := answerFrame(t, "video", browserAnswerSDP)
		writeBrowserFrame(t, conn, video)
		if got := agent.next(t); got != video {
			t.Fatalf("node received %s, want the video answer verbatim", got)
		}
		writeBrowserFrame(t, conn, unsupported("audio"))
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPAttribute)
	})

	t.Run("answer to an ICE restart offer", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		offerTo(t, relay, conn, sess, "video")
		first := answerFrame(t, "video", browserAnswerSDP)
		writeBrowserFrame(t, conn, first)
		if got := agent.next(t); got != first {
			t.Fatalf("node received %s, want the first answer verbatim", got)
		}
		restart := `{"type":"restart_ice","pc":"video"}`
		writeBrowserFrame(t, conn, restart)
		if got := agent.next(t); got != restart {
			t.Fatalf("node received %s, want the restart_ice", got)
		}
		offerTo(t, relay, conn, sess, "video")
		writeBrowserFrame(t, conn, unsupported("video"))
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPAttribute)
	})

	// A rebuilt client and a second device are the same thing here: a later
	// socket for the session, which displaces the one before it.
	t.Run("answer on a later socket of the session", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		first := attach(t, srv, relay, sess, token)
		next, err := session.NewStore(pool).MintSignalingToken(context.Background(), sess.ID, "")
		if err != nil {
			t.Fatalf("mint next token: %v", err)
		}
		conn, _, err := websocket.DefaultDialer.Dial(signalURL(srv, next.Plaintext), nil)
		if err != nil {
			t.Fatalf("dial next: %v", err)
		}
		t.Cleanup(func() { conn.Close() })
		// The first socket is displaced only once the later one is registered.
		if code := awaitClose(t, first); code != wsCloseTakenOver {
			t.Fatalf("first socket close code = %d, want %d", code, wsCloseTakenOver)
		}
		offerTo(t, relay, conn, sess, "video")
		writeBrowserFrame(t, conn, unsupported("video"))
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPAttribute)
	})

	t.Run("client offer", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		writeBrowserFrame(t, conn, `{"type":"offer","pc":"video","sdp":"v=0\r\na=key-mgmt:unused\r\n"}`)
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPAttribute)
	})

	t.Run("repeated member", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		offerTo(t, relay, conn, sess, "video")
		writeBrowserFrame(t, conn, `{"type":"answer","sdp":"v=0\r\n","sdp":"v=0\r\n"}`)
		expectRefused(t, pool, conn, agent, logs, sess, refusedRepeatedMember)
	})

	t.Run("sdp that is not a string", func(t *testing.T) {
		srv, relay, agent, logs := newLoggedServer(t, pool)
		sess, token := seedAssignedSession(t, pool)
		conn := attach(t, srv, relay, sess, token)
		offerTo(t, relay, conn, sess, "video")
		writeBrowserFrame(t, conn, `{"type":"answer","sdp":{"sdp":"v=0\r\n"}}`)
		expectRefused(t, pool, conn, agent, logs, sess, refusedSDPNotString)
	})
}

// A refusal ends one client's socket and nothing else: another session's
// client on the same relay goes on, and what it sends arrives byte for byte.
func TestRefusedClientFrameLeavesOtherClientsAlone(t *testing.T) {
	pool := testDB(t)
	srv, relay, agent, logs := newLoggedServer(t, pool)
	refusedSess, refusedToken := seedAssignedSession(t, pool)
	otherSess, otherToken := seedAssignedSession(t, pool)
	refused := attach(t, srv, relay, refusedSess, refusedToken)
	other := attach(t, srv, relay, otherSess, otherToken)

	writeBrowserFrame(t, refused, answerFrame(t, "video", browserAnswerSDP+unsupportedLine))
	expectRefused(t, pool, refused, agent, logs, refusedSess, refusedSDPAttribute)

	for _, frame := range []string{
		answerFrame(t, "video", browserAnswerSDP),
		answerFrame(t, "audio", browserAnswerSDP),
		`{"type":"ice","pc":"video","candidate":{"candidate":"candidate:1 1 udp 2122260223 192.0.2.1 50000 typ host","sdpMid":"video0","sdpMLineIndex":0}}`,
	} {
		writeBrowserFrame(t, other, frame)
		if got := agent.next(t); got != frame {
			t.Fatalf("node received %s, want %s verbatim", got, frame)
		}
	}
	agent.nothingElse(t)
}
