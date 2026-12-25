//! GPU-vendor detection for the `QUASAR_ENCODER` auto-default
//! (`session::settings::resolve_encoder_choice`). Detection order: the configured
//! render node's sysfs vendor, the `/dev/nvidia*` device nodes (CDI-injected
//! containers may expose no `/dev/dri` sysfs mapping, so the nvidia nodes are the
//! reliable NVIDIA signal), then a `/dev/dri/renderD*` scan.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
}

impl GpuVendor {
    pub fn as_str(self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "nvidia",
            GpuVendor::Amd => "amd",
            GpuVendor::Intel => "intel",
        }
    }
}

/// Which probe produced the vendor, for the `encoder-autodetect` and `encode-src-layout`
/// log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectSource {
    RenderNode,
    DrmDriver,
    NvidiaDev,
    DriScan,
}

impl DetectSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DetectSource::RenderNode => "render-node",
            DetectSource::DrmDriver => "drm-driver",
            DetectSource::NvidiaDev => "nvidia-dev",
            DetectSource::DriScan => "dri-scan",
        }
    }
}

/// Parse a sysfs PCI vendor id (`/sys/class/drm/<node>/device/vendor`, e.g. "0x10de").
pub fn parse_pci_vendor(raw: &str) -> Option<GpuVendor> {
    let s = raw.trim();
    let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    match u32::from_str_radix(hex, 16).ok()? {
        0x10de => Some(GpuVendor::Nvidia),
        // 0x1002 is the AMD/ATI GPU id; 0x1022 is AMD the CPU vendor, accepted defensively.
        0x1002 | 0x1022 => Some(GpuVendor::Amd),
        0x8086 => Some(GpuVendor::Intel),
        _ => None,
    }
}

/// First recognized vendor wins over the scanned `(node, raw vendor id)` list.
/// Callers pass the list sorted — read_dir order is arbitrary, so renderD numbering
/// must be imposed before this call for a deterministic pick on multi-GPU hosts.
pub fn vendor_from_scan(nodes: &[(String, String)]) -> Option<GpuVendor> {
    let recognized: Vec<(&str, GpuVendor)> = nodes
        .iter()
        .filter_map(|(node, id)| parse_pci_vendor(id).map(|v| (node.as_str(), v)))
        .collect();
    let (first_node, first) = *recognized.first()?;
    if recognized.iter().any(|&(_, v)| v != first) {
        tracing::info!(
            token = "encoder-autodetect-multi-vendor",
            nodes = ?recognized,
            "multiple GPU vendors detected; using {} ({first_node})",
            first.as_str()
        );
    }
    Some(first)
}

/// Detect the host's GPU vendor. `None` means no GPU signal was found.
pub fn detect() -> Option<(GpuVendor, DetectSource)> {
    detect_at(Path::new("/dev"), Path::new("/sys/class/drm"), &|k| {
        std::env::var(k).ok()
    })
}

/// Pure core of [`detect`]: `lookup` supplies `QUASAR_RENDER_NODE`'s raw value instead
/// of reading process env directly, so a caller resolving an encoder choice from an
/// injected lookup (`session::settings::resolve_encoder_choice_with`) never falls back
/// to the real process env here either.
pub fn detect_with(lookup: &dyn Fn(&str) -> Option<String>) -> Option<(GpuVendor, DetectSource)> {
    detect_at(Path::new("/dev"), Path::new("/sys/class/drm"), lookup)
}

/// The vendor of the GPU behind `render_node` alone; `None` is unknown. Unlike [`detect_with`],
/// `/dev/nvidia*` never answers for a named node: on a mixed host that is another GPU (#1534).
/// A value that names no node (`software`, empty) gets the host's vendor.
pub(crate) fn detect_render_node(render_node: &str) -> Option<(GpuVendor, DetectSource)> {
    if !render_node.starts_with("/dev/dri/") {
        return detect_with(&|_| None);
    }
    detect_render_node_at(
        Path::new("/sys/class/drm"),
        render_node,
        &crate::capacity::render_node_driver,
    )
}

fn detect_render_node_at(
    drm_sysfs: &Path,
    render_node: &str,
    driver_of: &dyn Fn(&Path) -> Option<String>,
) -> Option<(GpuVendor, DetectSource)> {
    let canon = crate::session::settings::canonicalize_render_node(render_node);
    if let Some(vendor) = sysfs_vendor(drm_sysfs, &canon) {
        return Some((vendor, DetectSource::RenderNode));
    }
    let vendor = match driver_of(Path::new(&canon))?.as_str() {
        "nvidia-drm" | "nouveau" => GpuVendor::Nvidia,
        "amdgpu" | "radeon" => GpuVendor::Amd,
        "i915" | "xe" => GpuVendor::Intel,
        _ => GpuVendor::Nvidia,
    };
    Some((vendor, DetectSource::DrmDriver))
}

fn detect_at(
    dev: &Path,
    drm_sysfs: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<(GpuVendor, DetectSource)> {
    if let Some(v) = vendor_for_configured_render_node(drm_sysfs, lookup) {
        return Some((v, DetectSource::RenderNode));
    }
    if has_nvidia_device_nodes(dev) {
        return Some((GpuVendor::Nvidia, DetectSource::NvidiaDev));
    }
    vendor_from_dri_scan(dev, drm_sysfs).map(|v| (v, DetectSource::DriScan))
}

fn vendor_for_configured_render_node(
    drm_sysfs: &Path,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Option<GpuVendor> {
    let raw = lookup("QUASAR_RENDER_NODE")?;
    if raw.is_empty() || !raw.starts_with("/dev/dri/") {
        return None;
    }
    sysfs_vendor(
        drm_sysfs,
        &crate::session::settings::canonicalize_render_node(&raw),
    )
}

fn sysfs_vendor(drm_sysfs: &Path, canon: &str) -> Option<GpuVendor> {
    let node = Path::new(canon).file_name()?;
    let id = std::fs::read_to_string(drm_sysfs.join(node).join("device/vendor")).ok()?;
    parse_pci_vendor(&id)
}

fn has_nvidia_device_nodes(dev: &Path) -> bool {
    if dev.join("nvidiactl").exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dev) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|e| {
        e.file_name()
            .to_str()
            .and_then(|n| n.strip_prefix("nvidia"))
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn vendor_from_dri_scan(dev: &Path, drm_sysfs: &Path) -> Option<GpuVendor> {
    let Ok(entries) = std::fs::read_dir(dev.join("dri")) else {
        return None;
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .filter(|n| n.starts_with("renderD"))
        .collect();
    names.sort();
    let nodes: Vec<(String, String)> = names
        .into_iter()
        .filter_map(|n| {
            std::fs::read_to_string(drm_sysfs.join(&n).join("device/vendor"))
                .ok()
                .map(|id| (n, id))
        })
        .collect();
    vendor_from_scan(&nodes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pci_vendor_known_ids() {
        assert_eq!(parse_pci_vendor("0x10de"), Some(GpuVendor::Nvidia));
        assert_eq!(parse_pci_vendor("0x10de\n"), Some(GpuVendor::Nvidia));
        assert_eq!(parse_pci_vendor("0x1002"), Some(GpuVendor::Amd));
        assert_eq!(parse_pci_vendor("0x1022"), Some(GpuVendor::Amd));
        assert_eq!(parse_pci_vendor("0x8086"), Some(GpuVendor::Intel));
    }

    #[test]
    fn parse_pci_vendor_rejects_unknown_and_junk() {
        assert_eq!(parse_pci_vendor("0x1234"), None);
        assert_eq!(parse_pci_vendor("10de"), None);
        assert_eq!(parse_pci_vendor(""), None);
        assert_eq!(parse_pci_vendor("0x"), None);
        assert_eq!(parse_pci_vendor("nvidia"), None);
    }

    #[test]
    fn vendor_from_scan_first_recognized_wins() {
        let nodes = vec![
            ("renderD128".into(), "0x8086\n".into()),
            ("renderD129".into(), "0x10de\n".into()),
        ];
        assert_eq!(vendor_from_scan(&nodes), Some(GpuVendor::Intel));
    }

    #[test]
    fn vendor_from_scan_skips_unrecognized_ids() {
        let nodes = vec![
            ("renderD128".into(), "0xdead".into()),
            ("renderD129".into(), "0x1002\n".into()),
        ];
        assert_eq!(vendor_from_scan(&nodes), Some(GpuVendor::Amd));
    }

    /// A `/dev` with NVIDIA's nodes and a sysfs whose `renderD9128` vendor file holds `id`.
    fn host_with_nvidia(id: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("dev")).unwrap();
        std::fs::write(root.path().join("dev/nvidiactl"), "").unwrap();
        let device = root.path().join("sys/renderD9128/device");
        std::fs::create_dir_all(&device).unwrap();
        if let Some(id) = id {
            std::fs::write(device.join("vendor"), id).unwrap();
        }
        root
    }

    const NODE: &str = "/dev/dri/renderD9128";

    fn host_vendor(root: &Path) -> Option<(GpuVendor, DetectSource)> {
        detect_at(&root.join("dev"), &root.join("sys"), &|k| {
            (k == "QUASAR_RENDER_NODE").then(|| NODE.to_string())
        })
    }

    #[test]
    fn a_readable_render_node_gives_the_host_detections_answer() {
        for (id, vendor) in [
            ("0x1002\n", GpuVendor::Amd),
            ("0x10de\n", GpuVendor::Nvidia),
            ("0x8086\n", GpuVendor::Intel),
        ] {
            let root = host_with_nvidia(Some(id));
            let want = Some((vendor, DetectSource::RenderNode));
            let got = detect_render_node_at(&root.path().join("sys"), NODE, &|_| {
                panic!("the driver is asked only when sysfs has no answer")
            });
            assert_eq!(got, want);
            assert_eq!(host_vendor(root.path()), want);
        }
    }

    // #1534: a mixed host's AMD session must not be taken for NVIDIA.
    #[test]
    fn an_unreadable_render_node_is_never_nvidia_by_its_neighbours_nodes() {
        for id in [None, Some("0x1af4\n")] {
            let root = host_with_nvidia(id);
            let sys = root.path().join("sys");
            let by_driver =
                |name: Option<&str>| detect_render_node_at(&sys, NODE, &|_| name.map(String::from));
            assert_eq!(by_driver(None), None);
            assert_eq!(by_driver(Some("virtio_gpu")), None);
            assert_eq!(
                by_driver(Some("amdgpu")),
                Some((GpuVendor::Amd, DetectSource::DrmDriver))
            );
            assert_eq!(
                by_driver(Some("nvidia-drm")),
                Some((GpuVendor::Nvidia, DetectSource::DrmDriver))
            );
            // The host-wide detection (encoder default, app GPU policy) is as it was.
            assert_eq!(
                host_vendor(root.path()),
                Some((GpuVendor::Nvidia, DetectSource::NvidiaDev))
            );
        }
    }

    #[test]
    fn vendor_from_scan_empty_is_none() {
        assert_eq!(vendor_from_scan(&[]), None);
        let junk = vec![("renderD128".to_string(), "garbage".to_string())];
        assert_eq!(vendor_from_scan(&junk), None);
    }
}
