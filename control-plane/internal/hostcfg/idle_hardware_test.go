package hostcfg

import (
	"encoding/json"
	"strings"
	"testing"
)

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

func TestVulkanEncodeExcludedWarningsByRenderNode(t *testing.T) {
	nvNode := "/dev/dri/by-path/pci-0000:01:00.0-render"
	amdNode := "/dev/dri/by-path/pci-0000:04:00.0-render"
	gpus := []hardwareReportGPU{
		{Index: 0, Vendor: "nvidia", RenderNode: nvNode, EncodeSlotsTotal: 3, VulkanEncodeExcluded: true},
		{Index: 1, Vendor: "amd", RenderNode: amdNode, EncodeSlotsTotal: 2, VulkanEncodeExcluded: false},
	}

	// Render node names the excluded GPU -> one warning, "will be used", gpu_index=0 serialized.
	exact := vulkanEncodeExcludedWarnings(gpus, nvNode)
	if len(exact) != 1 {
		t.Fatalf("exact match warnings = %+v, want 1", exact)
	}
	if exact[0].Code != "vulkan_encode_excluded" || exact[0].GPUIndex == nil || *exact[0].GPUIndex != 0 || exact[0].Recommended != "nvenc" {
		t.Fatalf("unexpected exact warning: %+v", exact[0])
	}
	if !strings.Contains(exact[0].Message, "will be used") || strings.Contains(exact[0].Message, "may be used") {
		t.Fatalf("exact match message must say 'will be used': %q", exact[0].Message)
	}
	raw, err := json.Marshal(exact[0])
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), `"gpu_index":0`) {
		t.Fatalf("gpu_index=0 omitted from JSON: %s", raw)
	}

	// Render node names the non-excluded GPU -> no warning.
	if got := vulkanEncodeExcludedWarnings(gpus, amdNode); len(got) != 0 {
		t.Fatalf("other GPU render node warnings = %+v, want none", got)
	}

	// Unmatched renderD path on a two-GPU host with one excluded -> one warning, "may be used".
	renderD := vulkanEncodeExcludedWarnings(gpus, "/dev/dri/renderD128")
	if len(renderD) != 1 || renderD[0].GPUIndex == nil || *renderD[0].GPUIndex != 0 || renderD[0].Recommended != "nvenc" {
		t.Fatalf("renderD warnings = %+v, want 1 for GPU 0", renderD)
	}
	if !strings.Contains(renderD[0].Message, "may be used") || strings.Contains(renderD[0].Message, "will be used") {
		t.Fatalf("unmatched renderD message must say 'may be used': %q", renderD[0].Message)
	}

	// Empty render node on the same two-GPU host -> one warning, "may be used".
	empty := vulkanEncodeExcludedWarnings(gpus, "")
	if len(empty) != 1 || empty[0].GPUIndex == nil || *empty[0].GPUIndex != 0 {
		t.Fatalf("empty render node warnings = %+v, want 1 for GPU 0", empty)
	}
	if !strings.Contains(empty[0].Message, "may be used") {
		t.Fatalf("empty render node message must say 'may be used': %q", empty[0].Message)
	}

	// Software render node -> no warning.
	if got := vulkanEncodeExcludedWarnings(gpus, "software"); len(got) != 0 {
		t.Fatalf("software render node warnings = %+v, want none", got)
	}

	// Unmatched render node skips excluded GPUs with 0 encode slots and sorts by index.
	multi := []hardwareReportGPU{
		{Index: 2, Vendor: "amd", RenderNode: amdNode, EncodeSlotsTotal: 2, VulkanEncodeExcluded: true},
		{Index: 1, Vendor: "nvidia", RenderNode: "/dev/dri/by-path/pci-0000:02:00.0-render", EncodeSlotsTotal: 0, VulkanEncodeExcluded: true},
		{Index: 0, Vendor: "nvidia", RenderNode: nvNode, EncodeSlotsTotal: 3, VulkanEncodeExcluded: true},
	}
	gotMulti := vulkanEncodeExcludedWarnings(multi, "/dev/dri/renderD128")
	if len(gotMulti) != 2 || *gotMulti[0].GPUIndex != 0 || gotMulti[0].Recommended != "nvenc" ||
		*gotMulti[1].GPUIndex != 2 || gotMulti[1].Recommended != "va" {
		t.Fatalf("multi excluded warnings = %+v, want GPU 0 (nvenc) then GPU 2 (va)", gotMulti)
	}
}
