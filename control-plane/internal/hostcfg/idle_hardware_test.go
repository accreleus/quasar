package hostcfg

import "testing"

func TestAutomaticEncoderHonoursVulkanEncodeExcluded(t *testing.T) {
	tests := []struct {
		vendor   string
		excluded bool
		want     string
	}{
		{"nvidia", false, "vulkan"},
		{"nvidia", true, "nvenc"},
		{"NVIDIA", true, "nvenc"},
		{"amd", false, "vulkan"},
		{"amd", true, "va"},
		{"AMD", true, "va"},
		{"intel", false, "va"},
		{"intel", true, "va"},
		{"unknown", false, ""},
		{"unknown", true, ""},
	}
	for _, tc := range tests {
		if got := automaticEncoder(tc.vendor, tc.excluded); got != tc.want {
			t.Errorf("automaticEncoder(%q, %v) = %q, want %q", tc.vendor, tc.excluded, got, tc.want)
		}
	}
}

func TestHardwareEvidenceSignatureChangesOnVulkanEncodeExcludedFlip(t *testing.T) {
	readiness := []byte(`[{"id":"media_probe_gpu0","status":"pass","source":"host_probe","observed_at":"2026-09-23T16:00:00Z"}]`)
	absent := []byte(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3}]`)
	explicitFalse := []byte(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3,"vulkan_encode_excluded":false}]`)
	excluded := []byte(`[{"index":0,"vendor":"nvidia","render_node":"/dev/dri/by-path/pci-0000:01:00.0-render","driver_identity":"nvidia:620.70.06","encode_slots_total":3,"vulkan_encode_excluded":true}]`)

	sigAbsent := hardwareEvidenceSignature(absent, readiness)
	sigFalse := hardwareEvidenceSignature(explicitFalse, readiness)
	sigExcluded := hardwareEvidenceSignature(excluded, readiness)
	if sigAbsent == "" || sigExcluded == "" {
		t.Fatalf("empty signature: absent=%q excluded=%q", sigAbsent, sigExcluded)
	}
	if sigAbsent != sigFalse {
		t.Fatalf("absent field must match explicit false: %q != %q", sigAbsent, sigFalse)
	}
	if sigAbsent == sigExcluded {
		t.Fatalf("vulkan_encode_excluded flip did not change hardwareEvidenceSignature: %q", sigExcluded)
	}
}
