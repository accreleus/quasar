package agentws

import (
	"encoding/json"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestSanitizeCapacityReason(t *testing.T) {
	reason := sanitizeCapacityReason("  probe\x00 failed\n" + strings.Repeat("界", 200))
	if !utf8.ValidString(reason) {
		t.Fatal("reason is not valid UTF-8")
	}
	if len(reason) > 512 {
		t.Fatalf("reason is %d bytes, want <= 512", len(reason))
	}
	if strings.ContainsAny(reason, "\x00\n") {
		t.Fatalf("reason contains control characters: %q", reason)
	}
}

func TestNormalizeCapacityReportCompatibilityAndFailClosed(t *testing.T) {
	gpu := GPUCapacity{Index: 0, VRAMMBTotal: 8192, EncodeSlotsTotal: 1}
	tests := []struct {
		name       string
		msg        CapacityMsg
		wantStatus string
		wantGPUs   int
		wantErr    bool
	}{
		{"legacy with gpu", CapacityMsg{GPUs: []GPUCapacity{gpu}}, "ok", 1, false},
		{"legacy empty", CapacityMsg{}, "unavailable", 0, false},
		{"ok empty", CapacityMsg{GPUDetection: "ok"}, "unavailable", 0, false},
		{"failed ignores gpu", CapacityMsg{GPUDetection: "failed", GPUs: []GPUCapacity{gpu}}, "failed", 0, false},
		{"invalid", CapacityMsg{GPUDetection: "maybe"}, "", 0, true},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			status, _, gpus, err := normalizeCapacityReport(tt.msg)
			if (err != nil) != tt.wantErr || status != tt.wantStatus || len(gpus) != tt.wantGPUs {
				t.Fatalf("status=%q gpus=%d err=%v", status, len(gpus), err)
			}
		})
	}
}

// Amendment 112 (#1793): GPUCapacity must preserve vulkan_encode_excluded across
// unmarshal + json.Marshal(gpus) so host_hardware_evidence stores it, while an
// absent field from an older agent reads as false.
func TestGPUCapacityCarriesVulkanEncodeExcluded(t *testing.T) {
	raw := []byte(`{
		"type":"capacity",
		"gpu_detection":"ok",
		"host":{"cpu_cores":8,"mem_mb":32768},
		"gpus":[
			{"index":0,"vendor":"nvidia","model":"RTX 5090","vram_mb_total":32768,"encode_slots_total":3,"render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","vulkan_encode_excluded":true},
			{"index":1,"vendor":"amd","model":"Radeon","vram_mb_total":16384,"encode_slots_total":2,"render_node":"/dev/dri/by-path/pci-0000:04:00.0-render","driver_identity":"vk:radv:Mesa 25.3.6"}
		]
	}`)
	var msg CapacityMsg
	if err := json.Unmarshal(raw, &msg); err != nil {
		t.Fatalf("unmarshal capacity: %v", err)
	}
	_, _, gpus, err := normalizeCapacityReport(msg)
	if err != nil {
		t.Fatalf("normalizeCapacityReport: %v", err)
	}
	if len(gpus) != 2 {
		t.Fatalf("len(gpus) = %d, want 2", len(gpus))
	}
	// This is the exact projection write in handler.go before ObserveHardwareReport.
	projected, err := json.Marshal(gpus)
	if err != nil {
		t.Fatalf("marshal projected gpus: %v", err)
	}
	var roundTrip []map[string]any
	if err := json.Unmarshal(projected, &roundTrip); err != nil {
		t.Fatalf("unmarshal projected gpus: %v", err)
	}
	if got, ok := roundTrip[0]["vulkan_encode_excluded"].(bool); !ok || !got {
		t.Fatalf("projected gpu[0] missing vulkan_encode_excluded=true: %s", projected)
	}
	if _, present := roundTrip[1]["vulkan_encode_excluded"]; present {
		t.Fatalf("projected gpu[1] should omit false vulkan_encode_excluded: %s", projected)
	}
}
