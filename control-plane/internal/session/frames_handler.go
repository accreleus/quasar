package session

import (
	"encoding/binary"
	"encoding/json"
	"errors"
	"log/slog"
	"math"
	"net/http"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/accreleus/quasar/control-plane/internal/auth"
	"github.com/accreleus/quasar/control-plane/internal/httpx"

	"github.com/accreleus/quasar/control-plane/internal/telemetry"
)

// Per-frame client records: upload and admin read. The record layout and every bound are in
// control-api.md, POST /v1/sessions/{id}/trace/frames; web/src/frames/frameRecorder.ts writes it.

const (
	framesVersion      = 1
	frameRecordBytes   = 28
	maxFramesBodyBytes = 384 * 1024
	maxFramesDataBytes = 256 * 1024
	// framesAcceptAfterEnd is how long after a session ended its records are still taken.
	framesAcceptAfterEnd = 10 * time.Minute
	// maxExactMs is the largest integer a float64 holds exactly.
	maxExactMs = 1 << 53

	defaultFramesLimit = 5000
	maxFramesLimit     = 20000
)

var uuidRE = regexp.MustCompile(`^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$`)

// framesChunk is the request and, once validated, the stored payload. The pointers are fields
// whose absence must not read as 0.
type framesChunk struct {
	Client        string   `json:"client"`
	View          string   `json:"view"`
	V             int      `json:"v"`
	Transport     string   `json:"transport"`
	BaseUnixMs    *float64 `json:"base_unix_ms"`
	BaseCaptureUs *int64   `json:"base_capture_us,omitempty"`
	Chunk         *int     `json:"chunk"`
	Chunks        int      `json:"chunks"`
	Overwritten   *int64   `json:"overwritten"`
	RecordBytes   int      `json:"record_bytes"`
	Data          []byte   `json:"data"`
}

// validate returns what is wrong with an untrusted chunk, "" when nothing is, and normalizes the
// fields a reader relies on.
func (c *framesChunk) validate() string {
	switch c.Client {
	case "":
		c.Client = telemetry.SourceBrowser
	case telemetry.SourceBrowser, telemetry.SourceNative:
	default:
		return "client must be browser or native"
	}
	c.View = strings.ToLower(c.View) // one spelling per view: it is half of a chunk's identity
	if !uuidRE.MatchString(c.View) {
		return "view must be a uuid"
	}
	if c.V != framesVersion || c.RecordBytes != frameRecordBytes {
		return "v must be 1 and record_bytes 28"
	}
	if c.Transport != transportWebTransport && c.Transport != transportWebRTC {
		return "transport must be webtransport or webrtc"
	}
	if c.Transport == transportWebRTC {
		c.BaseCaptureUs = nil
	}
	if c.BaseCaptureUs != nil && (*c.BaseCaptureUs < 0 || *c.BaseCaptureUs > maxExactMs) {
		return "base_capture_us is out of range"
	}
	if c.BaseUnixMs == nil || c.Chunk == nil || c.Overwritten == nil {
		return "base_unix_ms, chunk and overwritten are required"
	}
	if *c.Chunk < 0 || *c.Chunk >= c.Chunks || c.Chunks > telemetry.MaxFrameChunks {
		return "chunk must be below chunks, and chunks at most 16"
	}
	if *c.Overwritten < 0 {
		return "overwritten must not be negative"
	}
	if n := len(c.Data); n == 0 || n > maxFramesDataBytes || n%frameRecordBytes != 0 {
		return "data must be 1 to 9362 whole records"
	}
	return ""
}

func (h *Handler) handlePostTraceFrames(w http.ResponseWriter, r *http.Request) {
	user, _ := auth.UserFromContext(r.Context())
	id := r.PathValue("id")

	// 404 before 403, as in handlePostTraceEvents.
	sess, err := h.store.Get(r.Context(), id)
	if errors.Is(err, ErrNotFound) || (err == nil && parkedHidden(user, sess, false)) {
		httpx.WriteError(w, http.StatusNotFound, httpx.CodeNotFound, "session not found")
		return
	}
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not get session")
		return
	}
	if !canAccess(user, sess) {
		httpx.WriteError(w, http.StatusForbidden, httpx.CodeForbidden, "not your session")
		return
	}

	id = sess.ID // canonical spelling (#1100)
	if h.statsLimiter != nil && !h.statsLimiter.allow(id+"/trace/frames") {
		httpx.WriteError(w, http.StatusTooManyRequests, httpx.CodeRateLimited,
			"too many frame record posts; slow down")
		return
	}
	if sess.EndedAt != nil && time.Since(*sess.EndedAt) > framesAcceptAfterEnd {
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict,
			"the session ended too long ago to add frame records")
		return
	}

	var req framesChunk
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, maxFramesBodyBytes)).Decode(&req); err != nil {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed,
			"malformed or oversize frame records body")
		return
	}
	if msg := req.validate(); msg != "" {
		httpx.WriteError(w, http.StatusBadRequest, httpx.CodeValidationFailed, msg)
		return
	}
	// Clamped first: converting a float64 outside int64 is undefined.
	ts := int64(min(max(*req.BaseUnixMs, -1), maxExactMs))
	if !h.acceptTs(id, "trace_frames", ts) {
		httpx.WriteJSON(w, http.StatusAccepted, nil)
		return
	}

	payload, err := json.Marshal(req)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not store frame records")
		return
	}
	err = h.store.Telemetry().AppendFrames(r.Context(), id, telemetry.FramesInput{
		View: req.View, Chunk: *req.Chunk, TsUnixMs: ts, Payload: payload,
	})
	if errors.Is(err, telemetry.ErrFramesFull) {
		httpx.WriteError(w, http.StatusConflict, httpx.CodeConflict,
			"the session already holds the most frame records it may")
		return
	}
	if err != nil {
		slog.Warn("insert frame records failed", "session_id", id, "err", err)
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not store frame records")
		return
	}
	httpx.WriteJSON(w, http.StatusAccepted, nil)
}

type framesViewResp struct {
	View        string `json:"view"`
	Client      string `json:"client"`
	Transport   string `json:"transport"`
	Chunks      int    `json:"chunks"`
	Received    []int  `json:"received"`
	Overwritten int64  `json:"overwritten"`
}

// frameResp is one decoded record. A nil pointer is "not measured", never 0.
type frameResp struct {
	View            int      `json:"view"`
	Seq             *uint32  `json:"seq"`
	TsUnixMs        float64  `json:"ts_unix_ms"`
	HostTsUnixMs    *float64 `json:"host_ts_unix_ms"`
	CaptureTsUnixMs *float64 `json:"capture_ts_unix_ms"`
	RTPTimestamp    *uint32  `json:"rtp_timestamp"`
	LastArrivalMs   *float64 `json:"last_arrival_ms"`
	DecodeInMs      *float64 `json:"decode_in_ms"`
	DecodeMs        *float64 `json:"decode_ms"`
	PresentMs       *float64 `json:"present_ms"`
	SizeBytes       *uint32  `json:"size_bytes"`
	Lost            *uint8   `json:"lost"`
	Repaired        *uint8   `json:"repaired"`
	Keyframe        bool     `json:"keyframe"`
	Incomplete      bool     `json:"incomplete"`
	Overdrawn       bool     `json:"overdrawn"`
	Hidden          bool     `json:"hidden"`
}

// frameRef is one record inside the window: its chunk, its view, where it starts and its arrival.
type frameRef struct {
	chunk *framesChunk
	view  int
	off   int
	ts    float64
}

// decodeFrames turns stored chunks into the read's views and one page of its frames. Pure: the
// record bytes are the client's own claim, so nothing here may overflow, panic or read a "not
// measured" as a number.
func decodeFrames(events []telemetry.Event, clock *telemetry.Clock, fromMs, toMs int64, limit, offset int) ([]framesViewResp, []frameResp, string) {
	views := []framesViewResp{}
	index := map[string]int{}
	var refs []frameRef
	for _, e := range events {
		var c framesChunk
		if json.Unmarshal(e.Payload, &c) != nil || c.validate() != "" {
			continue
		}
		v, ok := index[c.View]
		if !ok {
			v = len(views)
			index[c.View] = v
			views = append(views, framesViewResp{
				View: c.View, Client: c.Client, Transport: c.Transport, Chunks: c.Chunks, Overwritten: *c.Overwritten,
			})
		}
		views[v].Received = append(views[v].Received, *c.Chunk)
		for off := 0; off < len(c.Data); off += frameRecordBytes {
			arrival := binary.LittleEndian.Uint32(c.Data[off+8:])
			if arrival == math.MaxUint32 {
				continue
			}
			ts := *c.BaseUnixMs + float64(arrival)/10
			if ts >= float64(fromMs) && ts <= float64(toMs) {
				refs = append(refs, frameRef{chunk: &c, view: v, off: off, ts: ts})
			}
		}
	}
	for i := range views {
		slices.Sort(views[i].Received)
	}
	slices.SortStableFunc(refs, func(a, b frameRef) int {
		switch {
		case a.ts < b.ts:
			return -1
		case a.ts > b.ts:
			return 1
		}
		return 0
	})

	next := ""
	refs = refs[min(offset, len(refs)):]
	if len(refs) > limit {
		refs = refs[:limit]
		next = strconv.Itoa(offset + limit)
	}
	frames := make([]frameResp, 0, len(refs))
	for _, ref := range refs {
		frames = append(frames, ref.decode(clock))
	}
	return views, frames, next
}

func (ref frameRef) decode(clock *telemetry.Clock) frameResp {
	b := ref.chunk.Data[ref.off : ref.off+frameRecordBytes]
	flags := binary.LittleEndian.Uint16(b[26:])
	key := measuredU32(b[4:])
	f := frameResp{
		View:          ref.view,
		Seq:           measuredU32(b[0:]),
		TsUnixMs:      tenths(ref.ts),
		LastArrivalMs: measuredMs(b[12:]),
		DecodeInMs:    measuredMs(b[14:]),
		DecodeMs:      measuredMs(b[16:]),
		PresentMs:     measuredMs(b[18:]),
		SizeBytes:     measuredU32(b[20:]),
		Lost:          measuredU8(b[24]),
		Repaired:      measuredU8(b[25]),
		Keyframe:      flags&1 != 0,
		Incomplete:    flags&2 != 0,
		Overdrawn:     flags&4 != 0,
		Hidden:        flags&8 != 0,
	}
	if ref.chunk.Transport == transportWebRTC {
		f.RTPTimestamp = key
	} else if key != nil && ref.chunk.BaseCaptureUs != nil {
		ms := tenths(float64(*ref.chunk.BaseCaptureUs)/1000 + float64(*key)/10)
		f.CaptureTsUnixMs = &ms
	}
	if clock != nil {
		// The offset is the client's too: an absurd one leaves JSON's range.
		if ms := ref.ts + clock.ClientOffsetMs; math.Abs(ms) <= maxExactMs {
			ms = tenths(ms)
			f.HostTsUnixMs = &ms
		}
	}
	return f
}

func tenths(ms float64) float64 { return math.Round(ms*10) / 10 }

func measuredMs(b []byte) *float64 {
	v := binary.LittleEndian.Uint16(b)
	if v == math.MaxUint16 {
		return nil
	}
	ms := float64(v) / 10
	return &ms
}

func measuredU32(b []byte) *uint32 {
	v := binary.LittleEndian.Uint32(b)
	if v == math.MaxUint32 {
		return nil
	}
	return &v
}

func measuredU8(v uint8) *uint8 {
	if v == math.MaxUint8 {
		return nil
	}
	return &v
}

func (h *Handler) handleAdminTraceFrames(w http.ResponseWriter, r *http.Request) {
	sess, ok := h.adminSessionOr404(w, r, r.PathValue("id"))
	if !ok {
		return
	}
	limit := defaultFramesLimit
	if n, err := strconv.Atoi(r.URL.Query().Get("limit")); err == nil && n > 0 {
		limit = min(n, maxFramesLimit)
	}
	offset, err := strconv.Atoi(r.URL.Query().Get("cursor"))
	if err != nil || offset < 0 {
		offset = 0
	}
	events, err := h.store.Telemetry().Frames(r.Context(), sess.ID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not read frame records")
		return
	}
	clock, err := h.store.Telemetry().Clock(r.Context(), sess.ID)
	if err != nil {
		httpx.WriteError(w, http.StatusInternalServerError, httpx.CodeInternal, "could not read frame records")
		return
	}
	fromMs, toMs := resolveWindow(r, sess)
	views, frames, next := decodeFrames(events, clock, fromMs, toMs, limit, offset)
	httpx.WriteJSON(w, http.StatusOK, map[string]any{
		"session_id":  sess.ID,
		"window":      traceWindowResp{FromMs: fromMs, ToMs: toMs},
		"clock":       clockJSON(clock),
		"views":       views,
		"frames":      frames,
		"next_cursor": nullable(next),
	})
}
