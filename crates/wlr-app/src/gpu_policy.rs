//! One GPU per display process: the wgpu renderer, the browser's hardware WebGL
//! and VAAPI decoding use the same device.
//!
//! The policy owns the process's one `GpuInstance` and chooses the renderer
//! adapter on it once, before any surface; every renderer of the process opens
//! on that adapter ([`GpuPolicy::open`]) and every surface must admit it. The
//! source of the choice is, in order: the explicit `WLR_RENDER_NODE` (the adapter
//! at that node's PCI address; without one the renderer refuses rather than
//! render on another GPU); otherwise the adapter wgpu chooses by default, mapped
//! to its render node through sysfs. When no node can be matched, Web and
//! VAAPI keep the deterministic node discovery and the reason is printed. The
//! choice is made once, on first use, and printed.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use wlr_host_env::drm;
use wlr_render::{Gpu, GpuInstance, RenderError};

/// The process GPU choice.
#[derive(Debug)]
pub struct GpuPolicy {
    /// The process's one instance; the adapter and every surface belong to it.
    instance: GpuInstance,
    /// The renderer adapter, or why there is none.
    adapter: Result<wgpu::Adapter, String>,
    /// Render node shared by Web and VAAPI; `None` keeps their own discovery.
    /// Independent of `adapter`: an explicit node holds even without a
    /// renderer adapter, and an adapter may have no matching node.
    node: Option<PathBuf>,
}

impl GpuPolicy {
    /// Render node for the browser and VAAPI, if one was matched or set.
    pub fn render_node(&self) -> Option<&Path> {
        self.node.as_deref()
    }

    /// DRM modifiers of the frames a browser on this GPU can hand to the renderer;
    /// empty where it has no DMA-BUF support.
    pub fn web_frame_modifiers(&self) -> Vec<u64> {
        #[cfg(target_os = "linux")]
        if let Ok(adapter) = &self.adapter {
            return wlr_render::web_frame_modifiers(adapter);
        }
        Vec::new()
    }

    /// The process's instance and the renderer adapter, which admit a surface before
    /// the device is open.
    ///
    /// # Errors
    /// No renderer adapter.
    pub fn renderer(&self) -> Result<(&GpuInstance, &wgpu::Adapter), RenderError> {
        match &self.adapter {
            Ok(adapter) => Ok((&self.instance, adapter)),
            Err(reason) => Err(RenderError::Initialization(reason.clone())),
        }
    }

    /// Opens the renderer on the chosen adapter.
    ///
    /// # Errors
    /// No renderer adapter, or device creation failed.
    pub fn open(&self) -> Result<Gpu, RenderError> {
        let (instance, adapter) = self.renderer()?;
        Gpu::open(instance.clone(), adapter.clone())
    }
}

/// The variable that names the only EGL vendor files the GL dispatcher reads.
#[cfg(target_os = "linux")]
pub const EGL_VENDOR_ENV: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";

/// NVIDIA's EGL vendor file, if its driver is installed.
///
/// A display process renders with Vulkan alone; the one EGL user in it is NVIDIA's
/// presentation on Wayland. Without a choice of vendor that loads the EGL of every
/// installed driver, Mesa with its LLVM among them.
#[cfg(target_os = "linux")]
pub fn nvidia_egl_vendor() -> Option<PathBuf> {
    find_nvidia_egl_vendor(&[
        Path::new("/etc/glvnd/egl_vendor.d"),
        Path::new("/usr/share/glvnd/egl_vendor.d"),
    ])
}

#[cfg(target_os = "linux")]
fn find_nvidia_egl_vendor(directories: &[&Path]) -> Option<PathBuf> {
    directories
        .iter()
        .map(|directory| directory.join("10_nvidia.json"))
        .find(|file| file.is_file())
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
            let explicit = drm::preferred_render_node().map_err(|error| error.to_string())?;
            let policy = decide(Gpu::instance(), explicit)?;
            wlr_content::load_trace::mark("gpu-policy-end");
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

/// Chooses the renderer adapter on `instance` and the render node for Web and
/// VAAPI; `explicit` is the configured render node, if any.
fn decide(instance: GpuInstance, explicit: Option<PathBuf>) -> Result<GpuPolicy, String> {
    if let Some(node) = explicit {
        drm::verify_node(&node).map_err(|error| error.to_string())?;
        let pci_address = drm::pci_address_of_node(&node).unwrap_or_else(|error| {
            report(&format!(
                "gpu policy: PCI address of {} unknown: {error}",
                node.display()
            ));
            None
        });
        let adapter = explicit_adapter(&instance, &node, pci_address.as_deref());
        match &adapter {
            Ok(_) => report(&format!(
                "gpu policy: explicit {} {} (PCI {}); renderer, Web and VAAPI use it",
                drm::RENDER_NODE_SETTING,
                node.display(),
                pci_address.as_deref().unwrap_or("unknown")
            )),
            Err(reason) => report(&format!(
                "gpu policy: {reason}; the renderer refuses, Web and VAAPI keep the node"
            )),
        }
        return Ok(GpuPolicy {
            instance,
            adapter,
            node: Some(node),
        });
    }
    let adapter = match Gpu::default_adapter(&instance, None) {
        Ok(adapter) => adapter,
        Err(error) => {
            report(&format!(
                "gpu policy: no renderer adapter ({error}); Web and VAAPI discover their node"
            ));
            return Ok(GpuPolicy {
                instance,
                adapter: Err(error.to_string()),
                node: None,
            });
        }
    };
    let info = adapter.get_info();
    let gpu = identity(&info.device_pci_bus_id, info.vendor, info.device);
    let described = describe(&info);
    let node = match drm::render_node_for_gpu(&gpu) {
        Ok((node, by)) => {
            report(&format!(
                "gpu policy: renderer adapter {described} → {} (matched by {by:?}); Web and VAAPI use it",
                node.display()
            ));
            Some(node)
        }
        Err(error) => {
            report(&format!(
                "gpu policy: renderer adapter {described} has no matching render node ({error}); Web and VAAPI discover their node"
            ));
            None
        }
    };
    Ok(GpuPolicy {
        instance,
        adapter: Ok(adapter),
        node,
    })
}

/// The adapter at the explicit render node `node`. Without one the renderer
/// refuses: rendering elsewhere would split the process across two GPUs.
fn explicit_adapter(
    instance: &GpuInstance,
    node: &Path,
    pci_address: Option<&str>,
) -> Result<wgpu::Adapter, String> {
    pci_address
        .and_then(|address| Gpu::adapter_at_pci(instance, address))
        .ok_or_else(|| {
            format!(
                "explicit {} {} (PCI {}) has no renderer adapter",
                drm::RENDER_NODE_SETTING,
                node.display(),
                pci_address.unwrap_or("unknown")
            )
        })
}

/// The adapter as a policy line names it.
fn describe(info: &wgpu::AdapterInfo) -> String {
    format!(
        "{} {:04x}:{:04x} PCI {}",
        info.name,
        info.vendor,
        info.device,
        Some(info.device_pci_bus_id.as_str())
            .filter(|address| !address.is_empty())
            .unwrap_or("unreported")
    )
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
    #[cfg(target_os = "linux")]
    #[test]
    fn the_egl_vendor_is_nvidia_or_left_to_the_dispatcher() {
        let root = tempfile::tempdir().unwrap();
        let [first, second] = ["etc", "usr"].map(|name| root.path().join(name));
        for directory in [&first, &second] {
            std::fs::create_dir(directory).unwrap();
        }
        std::fs::write(first.join("50_mesa.json"), "{}").unwrap();
        let find = || super::find_nvidia_egl_vendor(&[&first, &second]);
        assert_eq!(find(), None);
        let file = second.join("10_nvidia.json");
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(find(), Some(file));
    }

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

    /// An instance with only the noop backend: one adapter, no GPU, no node.
    fn noop_instance() -> GpuInstance {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop.enable = true;
        GpuInstance::new(descriptor)
    }

    #[test]
    fn renderer_opens_the_adapter_the_policy_chose() {
        let policy = decide(noop_instance(), None).expect("policy");
        let chosen = policy.adapter.as_ref().expect("noop adapter").clone();
        let gpu = policy.open().expect("renderer on the noop adapter");
        assert_eq!(gpu.adapter, chosen, "the renderer opens the chosen adapter");
        assert_eq!(
            gpu.instance, policy.instance,
            "the renderer shares the policy's instance"
        );
    }

    #[test]
    fn default_adapter_without_a_render_node_keeps_node_discovery() {
        let policy = decide(noop_instance(), None).expect("policy");
        assert!(policy.adapter.is_ok());
        assert_eq!(policy.render_node(), None);
    }

    #[test]
    fn no_adapter_is_an_explicit_renderer_error() {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::empty();
        let policy = decide(GpuInstance::new(descriptor), None).expect("policy");
        assert_eq!(policy.render_node(), None);
        match policy.open() {
            Err(RenderError::Initialization(reason)) => assert!(!reason.is_empty()),
            other => panic!("expected an initialization error, got {other:?}"),
        }
    }

    #[test]
    fn explicit_node_without_its_adapter_refuses_the_renderer() {
        let instance = noop_instance();
        let node = Path::new("/dev/dri/renderD128");
        for pci_address in [Some("0000:26:00.0"), None] {
            let reason = explicit_adapter(&instance, node, pci_address)
                .expect_err("no noop adapter sits at a PCI address");
            assert!(
                reason.contains("renderD128") && reason.contains("has no renderer adapter"),
                "reason: {reason}"
            );
        }
    }

    /// Live evidence: which adapter wgpu renders on here and which node follows.
    #[test]
    #[ignore = "host-specific: creates a Vulkan instance and reads /sys and /dev/dri"]
    fn host_gpu_policy_report() {
        let policy = process().expect("host GPU policy");
        println!("policy: {policy:?}");
        let gpu = policy.open().expect("host renderer");
        println!("renderer adapter: {:?}", gpu.adapter.get_info());
        assert_eq!(Ok(&gpu.adapter), policy.adapter.as_ref());
    }
}
