package session

import (
	"context"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

const testView = "0f8fad5b-d9cb-469f-a165-70867728950e"

// testRecord packs one record in the wire's own order; measured is the default, so a test names
// only the fields it is about.
type testRecord struct {
	seq, key, arrival, size                uint32
	lastArrival, decodeIn, decode, present uint16
	lost, repaired                         uint8
	flags                                  uint16
}

func (r testRecord) bytes() []byte {
	var b []byte
	b = binary.LittleEndian.AppendUint32(b, r.seq)
	b = binary.LittleEndian.AppendUint32(b, r.key)
	b = binary.LittleEndian.AppendUint32(b, r.arrival)
	for _, v := range []uint16{r.lastArrival, r.decodeIn, r.decode, r.present} {
		b = binary.LittleEndian.AppendUint16(b, v)
	}
	b = binary.LittleEndian.AppendUint32(b, r.size)
	b = append(b, r.lost, r.repaired)
	return binary.LittleEndian.AppendUint16(b, r.flags)
}

func framesBody(base float64, records ...testRecord) map[string]any {
	var data []byte
	for _, r := range records {
		data = append(data, r.bytes()...)
	}
	return map[string]any{
		"view": testView, "v": 1, "transport": "webtransport", "base_unix_ms": base,
		"base_capture_us": int64(base) * 1000, "chunk": 0, "chunks": 1, "overwritten": 0,
		"record_bytes": 28, "data": data,
	}
}

func framesEvent(t *testing.T, body map[string]any) telemetry.Event {
	t.Helper()
	raw, err := json.Marshal(body)
	if err != nil {
		t.Fatal(err)
	}
	return telemetry.Event{Source: telemetry.SourceBrowser, Type: telemetry.FramesType, Payload: raw}
}

func with(body map[string]any, key string, v any) map[string]any {
	if v == nil {
		delete(body, key)
	} else {
		body[key] = v
	}
	return body
}

func TestFramesChunkValidation(t *testing.T) {
	t.Parallel()
	big := make([]testRecord, 9363)
	cases := []struct {
		name string
		body map[string]any
		ok   bool
	}{
		{"valid", framesBody(1000, testRecord{}), true},
		{"the largest chunk", framesBody(1000, big[:9362]...), true},
		{"the last index", with(with(framesBody(1000, testRecord{}), "chunk", 15), "chunks", 16), true},
		{"one record too many", framesBody(1000, big...), false},
		{"no records", framesBody(1000), false},
		{"a part record", with(framesBody(1000), "data", make([]byte, 27)), false},
		{"another version", with(framesBody(1000, testRecord{}), "v", 2), false},
		{"another record size", with(framesBody(1000, testRecord{}), "record_bytes", 14), false},
		{"chunk at chunks", with(framesBody(1000, testRecord{}), "chunk", 1), false},
		{"negative chunk", with(framesBody(1000, testRecord{}), "chunk", -1), false},
		{"17 chunks", with(framesBody(1000, testRecord{}), "chunks", 17), false},
		{"no chunk", with(framesBody(1000, testRecord{}), "chunk", nil), false},
		{"no base", with(framesBody(1000, testRecord{}), "base_unix_ms", nil), false},
		{"no overwritten", with(framesBody(1000, testRecord{}), "overwritten", nil), false},
		{"negative overwritten", with(framesBody(1000, testRecord{}), "overwritten", -1), false},
		{"view not a uuid", with(framesBody(1000, testRecord{}), "view", "me"), false},
		{"unknown transport", with(framesBody(1000, testRecord{}), "transport", "quic"), false},
		{"unknown client", with(framesBody(1000, testRecord{}), "client", "agent"), false},
		{"negative capture base", with(framesBody(1000, testRecord{}), "base_capture_us", -1), false},
		{"capture base at the int64 edge", with(framesBody(1000, testRecord{}), "base_capture_us", int64(math.MaxInt64)), false},
	}
	for _, c := range cases {
		raw, _ := json.Marshal(c.body)
		var chunk framesChunk
		if err := json.Unmarshal(raw, &chunk); err != nil {
			t.Fatalf("%s: %v", c.name, err)
		}
		if msg := chunk.validate(); (msg == "") != c.ok {
			t.Errorf("%s: validate = %q, want ok %v", c.name, msg, c.ok)
		}
	}
	upper := framesChunk{View: strings.ToUpper(testView)}
	upper.validate()
	if upper.View != testView {
		t.Errorf("view kept as %q: one view would then hold a chunk twice", upper.View)
	}
}

func TestDecodeFrames(t *testing.T) {
	t.Parallel()
	const base = 1_735_689_600_000
	clock := &telemetry.Clock{ClientOffsetMs: -3.2, UncertaintyMs: 1}
	event := framesEvent(t, framesBody(base,
		testRecord{seq: 7, key: 45, arrival: 200, lastArrival: 12, decodeIn: 13, decode: 28, present: 96, size: 41822, lost: 0, repaired: 1, flags: 1 | 8},
		testRecord{seq: 6, key: 0, arrival: 100, flags: 2 | 4}))
	views, frames, next := decodeFrames([]telemetry.Event{event}, clock, base, base+1000, 10, 0)
	if len(views) != 1 || views[0].View != testView || len(views[0].Received) != 1 || next != "" {
		t.Fatalf("views = %+v, next %q", views, next)
	}
	if len(frames) != 2 || *frames[0].Seq != 6 || *frames[1].Seq != 7 {
		t.Fatalf("frames are not oldest arrival first: %+v", frames)
	}
	f := frames[1]
	got := []float64{f.TsUnixMs, *f.HostTsUnixMs, *f.CaptureTsUnixMs, *f.LastArrivalMs, *f.DecodeInMs, *f.DecodeMs, *f.PresentMs}
	want := []float64{base + 20, base + 16.8, base + 4.5, 1.2, 1.3, 2.8, 9.6}
	for i := range want {
		if math.Abs(got[i]-want[i]) > 0.01 {
			t.Errorf("value %d = %v, want %v", i, got[i], want[i])
		}
	}
	if *f.SizeBytes != 41822 || *f.Lost != 0 || *f.Repaired != 1 || !f.Keyframe || f.Incomplete || f.Overdrawn || !f.Hidden || f.RTPTimestamp != nil {
		t.Errorf("fields: %+v", f)
	}
	if !frames[0].Incomplete || !frames[0].Overdrawn || frames[0].Keyframe || frames[0].Hidden {
		t.Errorf("flags: %+v", frames[0])
	}
}

// The browser recorder writes these bytes: "writes the wire's 28 bytes" in
// web/src/frames/frameRecorder.test.ts.
func TestDecodeFramesReadsTheBrowsersBytes(t *testing.T) {
	t.Parallel()
	const base = 1_735_689_600_000
	data, err := hex.DecodeString("07000100a0860100688701000c000d001c0060005ea3000000010900")
	if err != nil {
		t.Fatal(err)
	}
	body := with(with(framesBody(base-10_000), "data", data), "base_capture_us", int64(base)*1000-10_000_000)
	_, frames, _ := decodeFrames([]telemetry.Event{framesEvent(t, body)}, nil, base, base+1000, 10, 0)
	if len(frames) != 1 {
		t.Fatalf("%d frames, want 1", len(frames))
	}
	f := frames[0]
	got := []float64{float64(*f.Seq), f.TsUnixMs, *f.CaptureTsUnixMs, *f.LastArrivalMs, *f.DecodeInMs, *f.DecodeMs, *f.PresentMs, float64(*f.SizeBytes)}
	want := []float64{65543, base + 20, base, 1.2, 1.3, 2.8, 9.6, 41822}
	for i := range want {
		if math.Abs(got[i]-want[i]) > 0.01 {
			t.Errorf("value %d = %v, want %v", i, got[i], want[i])
		}
	}
	if *f.Lost != 0 || *f.Repaired != 1 || !f.Keyframe || f.Incomplete || f.Overdrawn || !f.Hidden {
		t.Errorf("fields: %+v", f)
	}
}

func TestDecodeFramesNotMeasuredIsNullAndLongIsSaturated(t *testing.T) {
	t.Parallel()
	none := testRecord{seq: math.MaxUint32, key: math.MaxUint32, size: math.MaxUint32, lastArrival: math.MaxUint16,
		decodeIn: math.MaxUint16, decode: math.MaxUint16, present: math.MaxUint16, lost: math.MaxUint8, repaired: math.MaxUint8}
	long := testRecord{arrival: 1, present: math.MaxUint16 - 1, lost: math.MaxUint8 - 1}
	noArrival := testRecord{arrival: math.MaxUint32}
	_, frames, _ := decodeFrames([]telemetry.Event{framesEvent(t, framesBody(1000, none, long, noArrival))}, nil, 0, 1<<53, 10, 0)
	if len(frames) != 2 {
		t.Fatalf("%d frames, want 2: a record with no arrival is ignored", len(frames))
	}
	raw, _ := json.Marshal(frames[0])
	var m map[string]any
	_ = json.Unmarshal(raw, &m)
	for _, k := range []string{"seq", "host_ts_unix_ms", "capture_ts_unix_ms", "rtp_timestamp", "last_arrival_ms", "decode_in_ms",
		"decode_ms", "present_ms", "size_bytes", "lost", "repaired"} {
		if v, ok := m[k]; !ok || v != nil {
			t.Errorf("%s = %v (present %v), want null", k, v, ok)
		}
	}
	if *frames[1].PresentMs != 6553.4 || *frames[1].Lost != 254 {
		t.Errorf("saturated: present %v lost %v, want 6553.4 and 254", *frames[1].PresentMs, *frames[1].Lost)
	}
}

func TestDecodeFramesWebRTCKeyIsTheRTPTimestamp(t *testing.T) {
	t.Parallel()
	body := with(framesBody(1000, testRecord{key: 90_000}), "transport", "webrtc")
	_, frames, _ := decodeFrames([]telemetry.Event{framesEvent(t, body)}, nil, 0, 2000, 10, 0)
	if len(frames) != 1 || frames[0].CaptureTsUnixMs != nil || frames[0].RTPTimestamp == nil || *frames[0].RTPTimestamp != 90_000 {
		t.Fatalf("frames = %+v", frames)
	}
}

// The extremes a client may write: the answer must still be JSON.
func TestDecodeFramesExtremesStayJSON(t *testing.T) {
	t.Parallel()
	r := testRecord{key: math.MaxUint32 - 1, arrival: math.MaxUint32 - 1}
	body := with(framesBody(maxExactMs, r), "base_capture_us", int64(maxExactMs))
	for _, offset := range []float64{math.MaxFloat64, -math.MaxFloat64, 0} {
		_, frames, _ := decodeFrames([]telemetry.Event{framesEvent(t, body)}, &telemetry.Clock{ClientOffsetMs: offset}, 0, math.MaxInt64, 10, 0)
		if len(frames) != 1 {
			t.Fatalf("offset %g: %d frames, want 1", offset, len(frames))
		}
		if _, err := json.Marshal(frames); err != nil {
			t.Errorf("offset %g: %v", offset, err)
		}
	}
	junk := telemetry.Event{Type: telemetry.FramesType, Payload: json.RawMessage(`{"data":"AAAA"}`)}
	if views, frames, _ := decodeFrames([]telemetry.Event{junk}, nil, 0, math.MaxInt64, 10, 0); len(views) != 0 || len(frames) != 0 {
		t.Errorf("an invalid stored row was read: %+v %+v", views, frames)
	}
}

func TestDecodeFramesPagesTheWindow(t *testing.T) {
	t.Parallel()
	var records []testRecord
	for i := range uint32(7) {
		records = append(records, testRecord{seq: i, arrival: i * 10})
	}
	events := []telemetry.Event{framesEvent(t, framesBody(1000, records...))}
	// The window keeps 1001..1005 ms: seq 1 to 5.
	var seqs []uint32
	offset := 0
	for _, wantNext := range []string{"2", "4", ""} {
		_, frames, next := decodeFrames(events, nil, 1001, 1005, 2, offset)
		if next != wantNext {
			t.Fatalf("offset %d: next %q, want %q", offset, next, wantNext)
		}
		for _, f := range frames {
			seqs = append(seqs, *f.Seq)
		}
		offset += 2
	}
	if len(seqs) != 5 || seqs[0] != 1 || seqs[4] != 5 {
		t.Fatalf("seqs = %v, want 1..5", seqs)
	}
	if _, frames, next := decodeFrames(events, nil, 1001, 1005, 2, 1<<40); len(frames) != 0 || next != "" {
		t.Errorf("a cursor past the end: %d frames, next %q", len(frames), next)
	}
}

func TestTraceFramesHTTP(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	ctx := context.Background()
	_ = seed(t, pool, 4)
	toks := map[string]string{}
	ids := map[string]string{}
	for _, name := range []string{"owner", "other", "admin"} {
		u, err := authSvc.Register(ctx, name+"@test.local", name, "quasar-fixture-pw-03")
		if err != nil {
			t.Fatal(err)
		}
		ids[name] = u.ID
	}
	if _, err := pool.Exec(ctx, `UPDATE users SET role='admin' WHERE email='admin@test.local'`); err != nil {
		t.Fatal(err)
	}
	for name := range ids {
		toks[name] = loginTok(t, authSvc, name+"@test.local", "quasar-fixture-pw-03")
	}
	sid := sessionForUser(t, store, currentSeed(t, pool), ids["owner"])
	post := srv.URL + "/v1/sessions/" + sid + "/trace/frames"
	read := srv.URL + "/v1/admin/sessions/" + sid + "/trace/frames"
	const unknown = "/v1/sessions/00000000-0000-0000-0000-000000000000/trace/frames"
	good := func() map[string]any { return framesBody(float64(nowMs()), testRecord{seq: 1, size: 10}) }

	status := func(method, url, tok string, body any) int {
		t.Helper()
		resp := doJSON(t, method, url, tok, body)
		defer resp.Body.Close()
		return resp.StatusCode
	}
	for _, c := range []struct {
		name, method, url, tok string
		body                   any
		want                   int
	}{
		{"no token", "POST", post, "", good(), 401},
		{"another user", "POST", post, toks["other"], good(), 403},
		{"unknown session", "POST", srv.URL + unknown, toks["other"], good(), 404},
		{"malformed", "POST", post, toks["owner"], `{"data":"***"}`, 400},
		{"over the body bound", "POST", post, toks["owner"], with(good(), "padding", strings.Repeat("A", maxFramesBodyBytes)), 400},
		{"another version", "POST", post, toks["owner"], with(good(), "v", 2), 400},
		{"an implausible clock is dropped", "POST", post, toks["owner"], with(good(), "base_unix_ms", 1e300), 202},
		{"owner", "POST", post, toks["owner"], good(), 202},
		{"the same chunk again", "POST", post, toks["admin"], good(), 202},
		{"read without a token", "GET", read, "", nil, 401},
		{"read as the owner", "GET", read, toks["owner"], nil, 403},
		{"read of an unknown session as a user", "GET", srv.URL + strings.Replace(unknown, "/v1/", "/v1/admin/", 1), toks["owner"], nil, 403},
		{"read of an unknown session", "GET", srv.URL + strings.Replace(unknown, "/v1/", "/v1/admin/", 1), toks["admin"], nil, 404},
	} {
		if got := status(c.method, c.url, c.tok, c.body); got != c.want {
			t.Errorf("%s: %d, want %d", c.name, got, c.want)
		}
	}
	if n := countTraceEvents(t, pool, sid); n != 1 {
		t.Fatalf("%d rows stored, want the one chunk", n)
	}

	// The trace-events route never takes the reserved type.
	if got := status("POST", srv.URL+"/v1/sessions/"+sid+"/trace/events", toks["owner"], map[string]any{
		"events": []map[string]any{{"ts_unix_ms": nowMs(), "type": telemetry.FramesType}}}); got != 202 {
		t.Errorf("trace/events: %d, want 202", got)
	}
	if n := countTraceEvents(t, pool, sid); n != 1 {
		t.Errorf("trace/events stored a %s row", telemetry.FramesType)
	}

	resp := doJSON(t, "GET", read, toks["admin"], nil)
	var out struct {
		Views  []framesViewResp `json:"views"`
		Frames []frameResp      `json:"frames"`
		Next   *string          `json:"next_cursor"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&out); err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if len(out.Views) != 1 || len(out.Frames) != 1 || *out.Frames[0].Seq != 1 || out.Frames[0].HostTsUnixMs != nil || out.Next != nil {
		t.Errorf("read = %+v", out)
	}

	// No other trace read carries it.
	admin := srv.URL + "/v1/admin/sessions/" + sid
	for _, url := range []string{
		admin + "/trace", admin + "/trace/window", admin + "/trace/metrics", admin + "/trace/events",
		admin + "/trace/events?types=" + telemetry.FramesType, admin + "/diagnostic-bundle", admin + "/verdict",
		srv.URL + "/v1/sessions/" + sid + "/verdict",
	} {
		resp := doJSON(t, "GET", url, toks["admin"], nil)
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Errorf("%s: %d", url, resp.StatusCode)
		}
		if strings.Contains(string(body), telemetry.FramesType) || strings.Contains(string(body), "record_bytes") {
			t.Errorf("%s carries frame records", url)
		}
	}
}

func TestTraceFramesAcceptedForTenMinutesAfterTheEnd(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	ctx := context.Background()
	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(ctx, "owner@test.local", "owner", "quasar-fixture-pw-03")
	if err != nil {
		t.Fatal(err)
	}
	tok := loginTok(t, authSvc, "owner@test.local", "quasar-fixture-pw-03")
	sid := sessionForUser(t, store, currentSeed(t, pool), owner.ID)
	for i, c := range []struct {
		ago  time.Duration
		want int
	}{{9 * time.Minute, 202}, {11 * time.Minute, 409}} {
		if _, err := pool.Exec(ctx, `UPDATE sessions SET state='stopped', ended_at=$2 WHERE id=$1::uuid`,
			sid, time.Now().Add(-c.ago)); err != nil {
			t.Fatal(err)
		}
		body := with(with(framesBody(float64(nowMs()), testRecord{}), "chunk", i), "chunks", 2)
		resp := doJSON(t, "POST", srv.URL+"/v1/sessions/"+sid+"/trace/frames", tok, body)
		resp.Body.Close()
		if resp.StatusCode != c.want {
			t.Errorf("ended %v ago: %d, want %d", c.ago, resp.StatusCode, c.want)
		}
	}
}

// A full session's upload is 16 posts back to back. The limiter is asked before the cap, so the
// 17th is a 429, or the cap's 409 when the posts took long enough to earn a token back.
func TestTraceFramesTakesAFullSessionBackToBack(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(context.Background(), "owner@test.local", "owner", "quasar-fixture-pw-03")
	if err != nil {
		t.Fatal(err)
	}
	tok := loginTok(t, authSvc, "owner@test.local", "quasar-fixture-pw-03")
	sid := sessionForUser(t, store, currentSeed(t, pool), owner.ID)
	post := func(view string, chunk int) int {
		body := with(with(framesBody(float64(nowMs()), testRecord{}), "chunk", chunk), "chunks", 8)
		resp := doJSON(t, "POST", srv.URL+"/v1/sessions/"+sid+"/trace/frames", tok, with(body, "view", view))
		resp.Body.Close()
		return resp.StatusCode
	}
	const second = "11111111-1111-4111-8111-111111111111"
	for i := range telemetry.MaxFrameChunks {
		view := testView
		if i >= 8 {
			view = second
		}
		if got := post(view, i%8); got != http.StatusAccepted {
			t.Fatalf("post %d: %d, want 202", i+1, got)
		}
	}
	if got := post("22222222-2222-4222-8222-222222222222", 0); got != http.StatusTooManyRequests && got != http.StatusConflict {
		t.Errorf("post 17: %d, want 429 or 409", got)
	}
	if n := countTraceEvents(t, pool, sid); n != telemetry.MaxFrameChunks {
		t.Errorf("%d rows, want %d", n, telemetry.MaxFrameChunks)
	}
}

func TestTraceFramesSeventeenthChunkIsConflict(t *testing.T) {
	t.Parallel()
	pool := testDB(t)
	srv, authSvc, store := newMetricsServer(t, pool)
	ctx := context.Background()
	_ = seed(t, pool, 4)
	owner, err := authSvc.Register(ctx, "owner@test.local", "owner", "quasar-fixture-pw-03")
	if err != nil {
		t.Fatal(err)
	}
	tok := loginTok(t, authSvc, "owner@test.local", "quasar-fixture-pw-03")
	sid := sessionForUser(t, store, currentSeed(t, pool), owner.ID)
	for i := range telemetry.MaxFrameChunks {
		if err := store.Telemetry().AppendFrames(ctx, sid, telemetry.FramesInput{
			View: "11111111-1111-4111-8111-111111111111", Chunk: i, TsUnixMs: nowMs(),
			Payload: json.RawMessage(fmt.Sprintf(`{"view":"11111111-1111-4111-8111-111111111111","chunk":%d}`, i)),
		}); err != nil {
			t.Fatal(err)
		}
	}
	resp := doJSON(t, "POST", srv.URL+"/v1/sessions/"+sid+"/trace/frames", tok, framesBody(float64(nowMs()), testRecord{}))
	resp.Body.Close()
	if resp.StatusCode != http.StatusConflict {
		t.Fatalf("the 17th chunk: %d, want 409", resp.StatusCode)
	}
}
