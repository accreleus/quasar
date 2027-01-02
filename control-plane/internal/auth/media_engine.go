package auth

import (
	"fmt"
	"log/slog"
	"net/http"
	"strings"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
	"github.com/accreleus/quasar/control-plane/internal/semver"
)

// semantics: control-api.md §Media engine (amendment 125, #1878).
const mediaEngineHeader = "X-Quasar-Media-Engine"

const (
	MediaEngineGStreamer = "gstreamer"
	MediaEngineBrowser   = "browser"
)

// ValidMediaEngineName reports whether s is a media engine name on the wire: 1 to
// 32 of a-z 0-9 . _ - starting with a letter or digit. Which names exist is open.
func ValidMediaEngineName(s string) bool {
	if s == "" || len(s) > 32 {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c >= 'a' && c <= 'z', c >= '0' && c <= '9':
		case i > 0 && (c == '.' || c == '_' || c == '-'):
		default:
			return false
		}
	}
	return true
}

// parseMediaEngine reads "<name>[/<version>]" up to the first comma. stated is
// false for an absent header. A name outside the grammar comes back "": an
// unknown engine, which no rule applies to.
func parseMediaEngine(header string) (name, version string, stated bool) {
	value, _, _ := strings.Cut(header, ",")
	value = strings.TrimSpace(value)
	if value == "" {
		return "", "", false
	}
	name, version, _ = strings.Cut(value, "/")
	name = strings.ToLower(name)
	if !ValidMediaEngineName(name) {
		return "", "", true
	}
	if len(version) > 32 {
		version = ""
	}
	return name, version, true
}

// mediaEngineOf resolves the engine a launch plays with. With no statement, a
// request carrying Origin is a page in a browser (native builds send none), then
// one carrying the client version header is a native build: GStreamer, version
// unknown.
func mediaEngineOf(r *http.Request) (name, version string) {
	if n, v, stated := parseMediaEngine(r.Header.Get(mediaEngineHeader)); stated {
		return n, v
	}
	if r.Header.Get("Origin") != "" {
		return MediaEngineBrowser, ""
	}
	if r.Header.Get(clientVersionHeader) != "" {
		return MediaEngineGStreamer, ""
	}
	return MediaEngineBrowser, ""
}

// mediaEngineBelowFloor is the gate decision. Only GStreamer has a floor; a
// version that is absent or not strict MAJOR.MINOR.PATCH is below it. A floor
// that does not parse is no floor (config refuses one at startup).
func mediaEngineBelowFloor(name, version, minGStreamer string) bool {
	floor, ok := semver.ParseStrict(minGStreamer)
	if !ok || name != MediaEngineGStreamer {
		return false
	}
	v, ok := semver.ParseStrict(version)
	return !ok || semver.Compare(v, floor) < 0
}

// WithMediaEngineFloor sets QUASAR_MIN_GSTREAMER_VERSION; empty is no floor.
func (h *Handler) WithMediaEngineFloor(minGStreamerVersion string) *Handler {
	h.minGStreamerVersion = minGStreamerVersion
	return h
}

// RequireMediaEngine answers 426 media_engine_too_old to a launch whose media
// engine is below the operator's floor. It must be composed inside RequireAuth
// and must wrap POST /v1/sessions only: no other route may refuse for the media
// engine, or a floor would end running sessions. The statement is the client's
// own: it never authorizes anything.
func (h *Handler) RequireMediaEngine(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if h.minGStreamerVersion == "" {
			next.ServeHTTP(w, r)
			return
		}
		name, version := mediaEngineOf(r)
		if !mediaEngineBelowFloor(name, version, h.minGStreamerVersion) {
			next.ServeHTTP(w, r)
			return
		}
		user, _ := UserFromContext(r.Context())
		h.logger().Info("media engine below the floor; request refused",
			"route", r.Pattern, "user_id", user.ID, "media_engine", name,
			"reported_version", version, "min_version", h.minGStreamerVersion)
		h.writeMediaEngineTooOld(w, version)
	})
}

func (h *Handler) writeMediaEngineTooOld(w http.ResponseWriter, reported string) {
	had := "this client did not report its GStreamer version"
	if _, ok := semver.ParseStrict(reported); ok {
		had = "this client reported " + reported
	}
	body := map[string]any{
		"error": map[string]any{
			"code": httpx.CodeMediaEngineTooOld,
			"message": fmt.Sprintf("this server requires GStreamer %s or later for compatibility; %s. Update the client or its media runtime.",
				h.minGStreamerVersion, had),
		},
		"media_engine":             MediaEngineGStreamer,
		"min_media_engine_version": h.minGStreamerVersion,
	}
	if h.latestClientVersion != "" {
		body["latest_client_version"] = h.latestClientVersion
	}
	httpx.WriteJSON(w, http.StatusUpgradeRequired, body)
}

func (h *Handler) logger() *slog.Logger {
	if h.log != nil {
		return h.log
	}
	return slog.Default()
}
