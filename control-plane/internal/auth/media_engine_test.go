package auth

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestParseMediaEngine(t *testing.T) {
	for _, tc := range []struct {
		header, name, version string
		stated                bool
	}{
		{"gstreamer/1.28.8", "gstreamer", "1.28.8", true},
		{"gstreamer", "gstreamer", "", true},
		{" GStreamer/1.28.8 ", "gstreamer", "1.28.8", true},
		{"browser", "browser", "", true},
		{"none", "none", "", true},
		{"some-engine_2.x/9.9.9", "some-engine_2.x", "9.9.9", true},
		{"gstreamer/not a version", "gstreamer", "not a version", true},
		{"gstreamer/" + strings.Repeat("1", 33), "gstreamer", "", true},
		{"browser, browser", "browser", "", true},
		{"gstreamer/1.28.8, gstreamer/0.1.0", "gstreamer", "1.28.8", true},
		// A name outside the grammar is stated, and unknown.
		{"/1.28.8", "", "", true},
		{"-gstreamer", "", "", true},
		{"gst reamer/1.28.8", "", "", true},
		{strings.Repeat("a", 33), "", "", true},
		{"", "", "", false},
		{"   ", "", "", false},
	} {
		name, version, stated := parseMediaEngine(tc.header)
		if name != tc.name || version != tc.version || stated != tc.stated {
			t.Errorf("parseMediaEngine(%q) = %q, %q, %v; want %q, %q, %v",
				tc.header, name, version, stated, tc.name, tc.version, tc.stated)
		}
	}
}

// The gate's whole decision table (control-api.md §Media engine).
func TestRequireMediaEngine(t *testing.T) {
	const floor = "1.28.8"
	const origin = "https://quasar.example"
	for _, tc := range []struct {
		name          string
		floor         string
		engine        string // X-Quasar-Media-Engine; "" is absent
		origin        string // Origin; "" is absent
		clientVersion string // X-Quasar-Client-Version; "" is absent
		refused       bool
	}{
		{"no floor: an old GStreamer proceeds", "", "gstreamer/0.10.0", "", "0.6.0", false},
		{"no floor: a native client that states nothing proceeds", "", "", "", "0.6.0", false},
		{"at the floor", floor, "gstreamer/1.28.8", "", "0.7.0", false},
		{"above the floor", floor, "gstreamer/1.30.0", "", "0.7.0", false},
		{"the name is read without regard to case", floor, "GStreamer/1.28.8", "", "0.7.0", false},
		{"below the floor", floor, "gstreamer/1.28.7", "", "0.7.0", true},
		{"below the floor, no client version header", floor, "gstreamer/1.26.2", "", "", true},
		{"a stated GStreamer is not excused by an Origin", floor, "gstreamer/1.26.2", origin, "0.7.0", true},
		{"GStreamer with no version", floor, "gstreamer", "", "0.7.0", true},
		{"GStreamer with an unreadable version", floor, "gstreamer/1.28", "", "0.7.0", true},
		{"a leading v is not a version", floor, "gstreamer/v1.30.0", "", "0.7.0", true},
		{"a stated browser proceeds", floor, "browser", "", "0.7.0", false},
		{"a stated browser with a low version proceeds", floor, "browser/0.0.1", "", "0.7.0", false},
		{"a build with no media proceeds", floor, "none", "", "0.7.0", false},
		{"an unknown engine proceeds", floor, "other-engine/0.0.1", "", "0.7.0", false},
		{"a name outside the grammar is an unknown engine", floor, "gst reamer/9.9.9", "", "0.6.0", false},
		{"read up to the first comma", floor, "browser, gstreamer/0.1.0", "", "0.7.0", false},
		{"nothing stated, client version header: every released native build", floor, "", "", "0.6.0", true},
		{"nothing stated, Origin and client version header: a /play bundle from before the header", floor, "", origin, "0.6.0", false},
		{"nothing stated, Origin only: the web client", floor, "", origin, "", false},
		{"no header at all", floor, "", "", "", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			h := (&Handler{}).WithMediaEngineFloor(tc.floor)
			reached := false
			gated := h.RequireMediaEngine(http.HandlerFunc(func(http.ResponseWriter, *http.Request) { reached = true }))
			r := httptest.NewRequest(http.MethodPost, "/v1/sessions", nil)
			for header, value := range map[string]string{
				mediaEngineHeader: tc.engine, "Origin": tc.origin, clientVersionHeader: tc.clientVersion,
			} {
				if value != "" {
					r.Header.Set(header, value)
				}
			}
			rr := httptest.NewRecorder()
			gated.ServeHTTP(rr, r)
			if reached == tc.refused {
				t.Fatalf("handler reached = %v, want refused = %v (status %d)", reached, tc.refused, rr.Code)
			}
			if tc.refused && rr.Code != http.StatusUpgradeRequired {
				t.Fatalf("status = %d, want 426", rr.Code)
			}
		})
	}
}

func TestWriteMediaEngineTooOldBody(t *testing.T) {
	decode := func(t *testing.T, h *Handler, reported string) (map[string]any, string) {
		t.Helper()
		rr := httptest.NewRecorder()
		h.writeMediaEngineTooOld(rr, reported)
		if rr.Code != http.StatusUpgradeRequired {
			t.Fatalf("status = %d, want 426", rr.Code)
		}
		var body map[string]any
		if err := json.Unmarshal(rr.Body.Bytes(), &body); err != nil {
			t.Fatalf("decode body: %v", err)
		}
		errObj, _ := body["error"].(map[string]any)
		if errObj["code"] != "media_engine_too_old" {
			t.Errorf("error.code = %v, want media_engine_too_old", errObj["code"])
		}
		msg, _ := errObj["message"].(string)
		return body, msg
	}

	h := &Handler{minClientVersion: "0.5.0", latestClientVersion: "0.7.2", minGStreamerVersion: "1.28.8"}
	body, msg := decode(t, h, "1.26.2")
	if body["media_engine"] != "gstreamer" || body["min_media_engine_version"] != "1.28.8" {
		t.Errorf("media_engine, min_media_engine_version = %v, %v", body["media_engine"], body["min_media_engine_version"])
	}
	if body["latest_client_version"] != "0.7.2" {
		t.Errorf("latest_client_version = %v, want 0.7.2", body["latest_client_version"])
	}
	// The client met the client floor to get here: naming it would send the user after the wrong update.
	if _, ok := body["min_client_version"]; ok {
		t.Error("min_client_version present on a media engine refusal")
	}
	if !strings.Contains(msg, "1.28.8") || !strings.Contains(msg, "reported 1.26.2") {
		t.Errorf("message = %q, want both versions", msg)
	}

	// Only a version that parsed is echoed: the reported text is the client's.
	body, msg = decode(t, &Handler{minGStreamerVersion: "1.28.8"}, "<b>1.2</b>")
	if strings.Contains(msg, "<b>") || !strings.Contains(msg, "did not report its GStreamer version") {
		t.Errorf("message = %q, want no echo of an unreadable version", msg)
	}
	if _, ok := body["latest_client_version"]; ok {
		t.Error("latest_client_version present with no advisory configured")
	}
}
