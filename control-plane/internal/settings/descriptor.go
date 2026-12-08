package settings

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"net/http"
	"os"
	"slices"
	"strings"
	"sync"

	"github.com/accreleus/quasar/control-plane/internal/httpx"
)

// GET /v1/settings/descriptor. semantics: control-api.md §Settings descriptor.
// No region_input field differs by role, so every caller gets the same content.

type descriptor struct {
	Revision string            `json:"revision"`
	Groups   []descriptorGroup `json:"groups"`
}

type descriptorGroup struct {
	ID          string            `json:"id"`
	Title       string            `json:"title"`
	Description string            `json:"description,omitempty"`
	Fields      []descriptorField `json:"fields"`
}

type descriptorField struct {
	ID          string                 `json:"id"`
	Resource    string                 `json:"resource"`
	Kind        string                 `json:"kind"`
	Label       string                 `json:"label"`
	Help        string                 `json:"help,omitempty"`
	Constraints *descriptorConstraints `json:"constraints,omitempty"`
	Options     []descriptorOption     `json:"options,omitempty"`
}

type descriptorConstraints struct {
	Pattern string   `json:"pattern,omitempty"`
	Min     *float64 `json:"min,omitempty"`
	Max     *float64 `json:"max,omitempty"`
}

type descriptorOption struct {
	Value string `json:"value"`
	Label string `json:"label"`
}

// zoneTab belongs to the tz database LoadLocation (and so ValidTimezone) reads.
const zoneTab = "/usr/share/zoneinfo/zone.tab"

// zoneOptions is UTC and every zone.tab place ValidTimezone accepts; nil when
// the image has no zone.tab, so the field then carries no options.
func zoneOptions(path string) []descriptorOption {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil
	}
	names := []string{"UTC"}
	for _, line := range strings.Split(string(raw), "\n") {
		// country, coordinates, zone, comment
		f := strings.Split(line, "\t")
		if !strings.HasPrefix(line, "#") && len(f) >= 3 && ValidTimezone(f[2]) {
			names = append(names, f[2])
		}
	}
	slices.Sort(names)
	options := make([]descriptorOption, 0, len(names))
	for _, n := range slices.Compact(names) {
		options = append(options, descriptorOption{Value: n, Label: n})
	}
	return options
}

func buildDescriptor(zones []descriptorOption) descriptor {
	field := func(id, kind, label, help string) descriptorField {
		return descriptorField{ID: id, Resource: "region_input", Kind: kind, Label: label, Help: help}
	}
	timezone := field("region.timezone", "timezone", "Timezone", "")
	timezone.Options = zones
	locale := &descriptorConstraints{Pattern: languagePattern.String()}
	language := field("region.language", "choice", "Language", "Games and Steam start in this language where they have it.")
	language.Constraints = locale
	format := field("region.region_format", "choice", "Region format", "For dates, numbers and time.")
	format.Constraints = locale
	cursor := field("input.match_cursor", "choice", "Match cursor to my window", "")
	cursor.Options = []descriptorOption{{"auto", "Auto"}, {"on", "Always on"}, {"off", "Off"}}
	lo, hi := float64(MinMouseSensitivity), float64(MaxMouseSensitivity)
	sensitivity := field("input.mouse_sensitivity", "number", "Sensitivity", "")
	sensitivity.Constraints = &descriptorConstraints{Min: &lo, Max: &hi}

	groups := []descriptorGroup{
		{ID: "region", Title: "Region",
			Description: "The clock, language and formats your games and desktops start with. Follows you to every device and applies from your next launch.",
			Fields:      []descriptorField{timezone, language, format}},
		{ID: "input", Title: "Input",
			Description: "Keyboard, mouse and controller. Follows you to every device and applies from your next launch.",
			Fields: []descriptorField{
				cursor,
				sensitivity,
				field("input.raw_mouse", "toggle", "Raw mouse input (no acceleration)", ""),
				field("input.flip_scroll", "toggle", "Flip scroll direction", ""),
				field("input.nintendo_layout", "toggle", "Nintendo layout (swap A/B and X/Y)",
					"For Switch-style controllers: the button printed A acts as A in games."),
			}},
	}
	// Strings, slices and finite floats: Marshal cannot fail.
	content, _ := json.Marshal(groups)
	sum := sha256.Sum256(content)
	return descriptor{Revision: hex.EncodeToString(sum[:8]), Groups: groups}
}

var servedDescriptor = sync.OnceValue(func() descriptor { return buildDescriptor(zoneOptions(zoneTab)) })

// RegisterDescriptor wires the descriptor route; any signed-in user may read it.
func (h *Handler) RegisterDescriptor(mux httpx.Router, requireAuth func(http.Handler) http.Handler) {
	mux.Handle("GET /v1/settings/descriptor", requireAuth(http.HandlerFunc(handleDescriptor)))
}

func handleDescriptor(w http.ResponseWriter, _ *http.Request) {
	w.Header().Set("Cache-Control", "no-store")
	httpx.WriteJSON(w, http.StatusOK, servedDescriptor())
}
