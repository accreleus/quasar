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

// parseMediaEngine reads "<name>[/<version>]". ok is false for an absent or
// unreadable name; the version comes back verbatim (at most 32 bytes) and is
// validated only where a floor compares it.
func parseMediaEngine(header string) (name, version string, ok bool) {
	name, version, _ = strings.Cut(strings.TrimSpace(header), "/")
	name = strings.ToLower(name)
	if !ValidMediaEngineName(name) {
		return "", "", false
	}
	if len(version) > 32 {
		version = ""
	}
	return name, version, true
}

// mediaEngineOf resolves the engine a request plays with. With no readable
// statement, a request carrying the client version header is a native client
// (GStreamer, version unknown) and any other is a browser: the web client sends
// neither header.
func mediaEngineOf(r *http.Request) (name, version string) {
	if name, version, ok := parseMediaEngine(r.Header.Get(mediaEngineHeader)); ok {
		return name, version
	}
	if r.Header.Get(clientVersionHeader) != "" {
		return MediaEngineGStreamer, ""
	}
	return MediaEngineBrowser, ""
}

// mediaEngineBelowFloor is the gate decision. Only GStreamer has a floor; a
// version that is absent or not MAJOR.MINOR.PATCH cannot be shown to meet it.
// A floor that does not parse is no floor (config refuses one at startup).
func mediaEngineBelowFloor(name, version, minGStreamer string) bool {
	min, ok := semver.Parse(minGStreamer)
	if !ok || name != MediaEngineGStreamer {
		return false
	}
	v, ok := semver.Parse(version)
	return !ok || semver.Compare(v, min) < 0
}

// WithMediaEngineFloor sets QUASAR_MIN_GSTREAMER_VERSION; empty is no floor.
func (h *Handler) WithMediaEngineFloor(minGStreamerVersion string) *Handler {
	h.minGStreamerVersion = minGStreamerVersion
	return h
}

// RequireMediaEngine answers 426 media_engine_too_old to a request whose media
// engine is below the operator's floor. It must be composed inside RequireAuth
// and wraps only the routes that hand out a stream (launch, the two reconnect
// mints). The statement is the client's own: it never authorizes anything.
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
	had := "this client did not report a version it can read"
	if _, ok := semver.Parse(reported); ok {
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
