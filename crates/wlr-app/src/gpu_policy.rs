//! One GPU per display process: the wgpu renderer, the browser's hardware WebGL
//! and VAAPI decoding use the same device.
//!
//! The source of the choice is, in order: the explicit `WLR_RENDER_NODE` (wgpu then
//! prefers the adapter at that node's PCI address); otherwise the adapter wgpu
//! chooses by default, mapped to its render node through sysfs. When no node can
//! be matched, Web and VAAPI keep the deterministic node discovery and the reason
//! is printed. The choice is made once, on first use, and printed.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use wlr_host_env::drm;

/// The process GPU choice.
#[derive(Debug)]
pub struct GpuPolicy {
    /// Render node shared by Web and VAAPI; `None` keeps their own discovery.
    node: Option<PathBuf>,
    /// PCI address of the adapter wgpu must render on, when known.
    pci_address: Option<String>,
}

impl GpuPolicy {
    /// Render node for the browser and VAAPI, if one was matched or set.
    pub fn render_node(&self) -> Option<&Path> {
        self.node.as_deref()
    }
    /// PCI address for [`wlr_render::Gpu::new_on`].
    pub fn pci_address(&self) -> Option<&str> {
        self.pci_address.as_deref()
    }
    /// Reports when the renderer did not get the adapter this policy chose.
    pub fn report_adapter(&self, gpu: &wlr_render::Gpu) {
        if let Some(wanted) = &self.pci_address
            && gpu.pci_address().as_deref() != Some(wanted.as_str())
        {
            report(&format!(
                "gpu policy: renderer adapter {:?} differs from the chosen PCI {wanted} (no compatible adapter there)",
                gpu.pci_address()
            ));
        }
    }
}

/// Writes one policy line to the diagnostic stream. A display worker under the
/// manager has stdout on `/dev/null` and stderr in the service journal, so a
/// choice or a refused render node must go to stderr to be seen at all.
fn report(line: &str) {
    eprintln!("{line}");
}

static POLICY: OnceLock<Result<GpuPolicy, String>> = OnceLock::new();

/// The process GPU policy, decided on first use; it also pins the VAAPI node.
///
/// # Errors
/// A malformed or unverifiable explicit `WLR_RENDER_NODE`, which is never ignored.
pub fn process() -> anyhow::Result<&'static GpuPolicy> {
    POLICY
        .get_or_init(|| {
            let policy = decide()?;
            if let Some(node) = &policy.node
                && let Err(error) = wlr_video::use_vaapi_render_node(node.clone())
            {
                report(&format!(
                    "gpu policy: VAAPI keeps its own render node: {error}"
                ));
            }
            Ok(policy)
        })
        .as_ref()
        .map_err(|reason| anyhow::anyhow!("{reason}"))
}

fn decide() -> Result<GpuPolicy, String> {
    if let Some(node) = drm::preferred_render_node().map_err(|error| error.to_string())? {
        drm::verify_node(&node).map_err(|error| error.to_string())?;
        let pci_address = drm::pci_address_of_node(&node).unwrap_or_else(|error| {
            report(&format!(
                "gpu policy: PCI address of {} unknown: {error}",
                node.display()
            ));
            None
        });
        report(&format!(
            "gpu policy: explicit {} {} (PCI {}); renderer, Web and VAAPI use it",
            drm::RENDER_NODE_SETTING,
            node.display(),
            pci_address.as_deref().unwrap_or("unknown")
        ));
        return Ok(GpuPolicy {
            node: Some(node),
            pci_address,
        });
    }
    let info = match wlr_render::Gpu::default_adapter(&wlr_render::Gpu::instance(), None) {
        Ok(adapter) => adapter.get_info(),
        Err(error) => {
            report(&format!(
                "gpu policy: no renderer adapter ({error}); Web and VAAPI discover their node"
            ));
            return Ok(GpuPolicy {
                node: None,
                pci_address: None,
            });
        }
    };
    let gpu = identity(&info.device_pci_bus_id, info.vendor, info.device);
    let adapter = format!(
        "{} {:04x}:{:04x} PCI {}",
        info.name,
        info.vendor,
        info.device,
        gpu.pci_address.as_deref().unwrap_or("unreported")
    );
    match drm::render_node_for_gpu(&gpu) {
        Ok((node, by)) => {
            report(&format!(
                "gpu policy: renderer adapter {adapter} → {} (matched by {by:?}); Web and VAAPI use it",
                node.display()
            ));
            let pci_address = match by {
                drm::NodeMatch::PciAddress => gpu.pci_address,
                drm::NodeMatch::PciIds => drm::pci_address_of_node(&node).ok().flatten(),
            };
            Ok(GpuPolicy {
                node: Some(node),
                pci_address,
            })
        }
        Err(error) => {
            report(&format!(
                "gpu policy: renderer adapter {adapter} has no matching render node ({error}); Web and VAAPI discover their node"
            ));
            Ok(GpuPolicy {
                node: None,
                pci_address: gpu.pci_address,
            })
        }
    }
}

/// The adapter's PCI identity as Vulkan reports it; wgpu leaves the address
/// empty without `VK_EXT_pci_bus_info`.
fn identity(pci_bus_id: &str, vendor: u32, device: u32) -> drm::GpuIdentity {
    drm::GpuIdentity {
        pci_address: Some(pci_bus_id.to_owned()).filter(|address| !address.is_empty()),
        vendor,
        device,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreported_pci_address_is_absent_not_empty() {
        assert_eq!(identity("", 0x8086, 0x7d51).pci_address, None);
        assert_eq!(
            identity("0000:00:02.0", 0x8086, 0x7d51),
            drm::GpuIdentity {
                pci_address: Some("0000:00:02.0".into()),
                vendor: 0x8086,
                device: 0x7d51,
            }
        );
    }

    /// Child half of `policy_lines_survive_a_worker_without_stdout`.
    #[test]
    #[ignore = "run by policy_lines_survive_a_worker_without_stdout in a child process"]
    fn report_child() {
        report(
            "gpu policy: renderer adapter X PCI 0000:03:00.0 has no matching render node (render node device is not a display controller)",
        );
    }

    #[test]
    fn policy_lines_survive_a_worker_without_stdout() {
        // The manager starts display workers with stdout on /dev/null and stderr
        // inherited into its journal; the policy reason must reach the latter.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gpu_policy::tests::report_child",
                "--ignored",
                "--nocapture",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(output.status.success());
        let journal = String::from_utf8_lossy(&output.stderr);
        assert!(
            journal.contains("0000:03:00.0") && journal.contains("not a display controller"),
            "journal: {journal}"
        );
    }

    /// Live evidence: which adapter wgpu renders on here and which node follows.
    #[test]
    #[ignore = "host-specific: creates a Vulkan instance and reads /sys and /dev/dri"]
    fn host_gpu_policy_report() {
        let policy = process().expect("host GPU policy");
        println!("policy: {policy:?}");
        let gpu = wlr_render::Gpu::new_on(wlr_render::Gpu::instance(), None, policy.pci_address())
            .expect("host renderer");
        println!("renderer adapter: {:?}", gpu.adapter.get_info());
        assert_eq!(gpu.pci_address().as_deref(), policy.pci_address());
    }
}
