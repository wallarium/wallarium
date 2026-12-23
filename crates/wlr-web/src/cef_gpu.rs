//! Explicit hardware authority for one render node, one system ICD and its sysfs metadata.
//!
//! Nothing here names a machine: the render node, GPU vendor, Vulkan manifest
//! catalogs, driver library and loader are discovered by fixed rules (see
//! [`Hardware::open_system`]) and admitted only when root-controlled.

use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::WebError;
use rustix::fs::{Mode, OFlags, ResolveFlags};

const MAX_ICD: u64 = 64 * 1024;
pub(crate) const EXPECTED_NODE: &str = "WLR_CEF_GPU_NODE";
const ICD_DEST: &str = "/wlr-gpu/icd.json";
const EGL_VENDOR_DEST: &str = "/wlr-gpu/egl.json";
const EGL_VENDOR_ENV: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
const NVIDIA_EGL: &str = "libEGL_nvidia.so.0";
const PCI_DEVICES: &str = "/sys/bus/pci/devices";
/// WebGL, page raster and compositing on the GPU through ANGLE/Vulkan. Frames
/// still reach the host through shared memory (OnPaint): this profile serves GPUs
/// without the DMA-BUF frame path. Without GPU compositing Chromium rasterizes
/// Canvas 2D in software on the renderer main thread (decision
/// `web/shm-frames-gpu-compositing`).
pub(crate) const HARDWARE_FLAGS: [&str; 4] = [
    "--ozone-platform=headless",
    "--use-gl=angle",
    "--use-angle=vulkan",
    "--disable-software-rasterizer",
];
/// The same with frames as DMA-BUF.
pub(crate) const ACCELERATED_FLAGS: [&str; 4] = [
    "--ozone-platform=wayland",
    "--use-gl=angle",
    "--use-angle=vulkan",
    "--disable-software-rasterizer",
];
/// [`ACCELERATED_FLAGS`] with ANGLE on the driver's GL ([`Angle::Gl`]).
pub(crate) const ACCELERATED_GL_FLAGS: [&str; 4] = [
    "--ozone-platform=wayland",
    "--use-gl=angle",
    ANGLE_GL,
    "--disable-software-rasterizer",
];
const ANGLE_GL: &str = "--use-angle=gl-egl";
pub(crate) const CPU_FLAGS: [&str; 5] = [
    "--ozone-platform=headless",
    "--disable-gpu",
    "--disable-gpu-compositing",
    "--use-gl=angle",
    "--use-angle=swiftshader",
];

/// The driver interface under ANGLE on the DMA-BUF frame path (decision
/// `web/angle-gl-on-nvidia`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Angle {
    Vulkan,
    /// EGL and OpenGL of NVIDIA's driver, whose Vulkan keeps the GPU at its highest
    /// clock under a page the browser cannot draw at the full rate.
    Gl,
}

impl Angle {
    /// The interface of a DMA-BUF launch, by its flags; `None` for another launch.
    pub(crate) fn of_launch(arguments: &[String]) -> Option<Self> {
        let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
        has(crate::cef_gpu_frames::PATH_ARG).then(|| {
            if has(ANGLE_GL) {
                Self::Gl
            } else {
                Self::Vulkan
            }
        })
    }
}

/// NVIDIA's EGL library for ANGLE on GL, where that is measured to cost less: on
/// NVIDIA's own driver. The path is the resolved one, as for the Vulkan driver: a link
/// through `/etc/alternatives` leads nowhere in the sandbox. A missing or unusable
/// library leaves Vulkan, not a refusal.
fn nvidia_egl(layout: &Layout, nvidia: bool) -> Option<PathBuf> {
    let find = |library| find_library(layout, library).ok().flatten();
    if !nvidia {
        return None;
    }
    find("libEGL.so.1")?;
    Some(find(NVIDIA_EGL)?.target)
}

/// The one browser launch profile, chosen from whether the DMA-BUF frame path is
/// configured and whether a hardware render node is admitted. Its launch flags,
/// scope limits and frame transport all derive from this single selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BrowserProfile {
    /// Software WebGL and composition; frames through shared memory.
    Cpu,
    /// GPU raster and composition; frames through shared memory.
    GpuSharedMemory,
    /// GPU raster and composition; frames exported as DMA-BUF.
    GpuDmabuf(Angle),
}

impl BrowserProfile {
    /// The DMA-BUF frame path implies a hardware node and wins over shared memory.
    pub(crate) fn select(dmabuf_frames: Option<Angle>, hardware: bool) -> Self {
        if let Some(angle) = dmabuf_frames {
            Self::GpuDmabuf(angle)
        } else if hardware {
            Self::GpuSharedMemory
        } else {
            Self::Cpu
        }
    }

    pub(crate) fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Cpu => &CPU_FLAGS,
            Self::GpuSharedMemory => &HARDWARE_FLAGS,
            Self::GpuDmabuf(Angle::Vulkan) => &ACCELERATED_FLAGS,
            Self::GpuDmabuf(Angle::Gl) => &ACCELERATED_GL_FLAGS,
        }
    }

    /// Both hardware profiles composite on the GPU, so their composition and
    /// capture buffers are charged to the scope (decision
    /// `web/shm-frames-gpu-compositing`); only the CPU profile composites in software.
    pub(crate) fn scope(self) -> crate::sandbox::ScopeProfile {
        match self {
            Self::Cpu => crate::sandbox::ScopeProfile::SoftwareComposited,
            Self::GpuSharedMemory | Self::GpuDmabuf(_) => {
                crate::sandbox::ScopeProfile::GpuComposited
            }
        }
    }

    /// ANGLE's backend, as named in the helper policy diagnostic.
    pub(crate) fn backend_label(self) -> &'static str {
        match self {
            Self::Cpu => "angle-swiftshader",
            Self::GpuSharedMemory | Self::GpuDmabuf(Angle::Vulkan) => "angle-vulkan",
            Self::GpuDmabuf(Angle::Gl) => "angle-gl",
        }
    }

    /// How frames reach the host, as named in the helper policy diagnostic.
    pub(crate) fn frames_label(self) -> &'static str {
        match self {
            Self::Cpu | Self::GpuSharedMemory => "shared-memory",
            Self::GpuDmabuf(_) => "dmabuf",
        }
    }
}

fn unavailable(reason: &str) -> WebError {
    WebError::IsolationUnavailable(format!("hardware WebGL: {reason}"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NodeIdentity {
    minor: u32,
    device: u64,
    inode: u64,
    rdev: u64,
}
impl NodeIdentity {
    fn from_metadata(metadata: &Metadata, name: &str) -> Result<Self, WebError> {
        let minor =
            wlr_host_env::drm::verify_metadata(metadata, name).map_err(|error| match error {
                wlr_host_env::SysError::Untrusted { reason, .. } => unavailable(reason),
                other => sys_unavailable(other),
            })?;
        Ok(Self {
            minor,
            device: metadata.dev(),
            inode: metadata.ino(),
            rdev: metadata.rdev(),
        })
    }
    fn encode(self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.minor, self.device, self.inode, self.rdev
        )
    }
    fn decode(value: &str) -> Result<Self, WebError> {
        if value.len() > 96 || !value.is_ascii() {
            return Err(unavailable("invalid expected render identity envelope"));
        }
        let fields = value
            .split(':')
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| unavailable("malformed expected render identity"))?;
        let [minor, device, inode, rdev] = fields.as_slice() else {
            return Err(unavailable("incomplete expected render identity"));
        };
        let minor = u32::try_from(*minor).map_err(|_| unavailable("render minor overflow"))?;
        let identity = Self {
            minor,
            device: *device,
            inode: *inode,
            rdev: *rdev,
        };
        if minor < 128
            || *inode == 0
            || rustix::fs::major(*rdev) != 226
            || rustix::fs::minor(*rdev) != minor
            || identity.encode() != value
        {
            return Err(unavailable("noncanonical expected render identity"));
        }
        Ok(identity)
    }
    fn name(self) -> String {
        format!("renderD{}", self.minor)
    }
    pub(crate) fn path(self) -> PathBuf {
        Path::new(DRI).join(self.name())
    }
    fn verify(self, metadata: &Metadata) -> Result<(), WebError> {
        if Self::from_metadata(metadata, &self.name())? != self {
            return Err(unavailable(
                "mounted render identity differs from retained authority",
            ));
        }
        Ok(())
    }
    pub(crate) fn label(self) -> String {
        format!(
            "render_minor={} authority_dev={} authority_ino={} authority_rdev={}",
            self.minor, self.device, self.inode, self.rdev
        )
    }
}

/// Files have real shared ownership: config, in-flight launch and recovery retain
/// the same validated inode authorities. Cloning config never re-adopts a pathname.
#[derive(Debug)]
pub(crate) struct Hardware {
    render: File,
    sysfs: File,
    icd: File,
    /// The one EGL vendor ANGLE's GL may load; without it every installed vendor is
    /// loaded, Mesa with its LLVM among them.
    egl_vendor: Option<File>,
    loader: File,
    identity: NodeIdentity,
    sysfs_parent: PathBuf,
    sysfs_render: PathBuf,
    /// Name of the device on the PCI bus; `None` for a GPU that is not on it.
    pci_address: Option<String>,
    nvidia: Option<nvidia::Nvidia>,
    description: String,
}
impl Hardware {
    /// The automatic policy: the explicit render node, otherwise every render node
    /// by ascending minor with the preferred node first; the first display-class
    /// PCI GPU admitted by the optional allow/deny lists whose vendor has a trusted
    /// system Vulkan ICD is chosen.
    pub(crate) fn open_system(selection: &GpuSelection) -> Result<Self, WebError> {
        let layout = Layout::system();
        let candidates = match &selection.node {
            Some(node) => vec![node.clone()],
            None => selection.order(
                wlr_host_env::drm::render_node_paths(Path::new(DRI))
                    .map_err(sys_unavailable)?
                    .into_iter()
                    .map(|(_, path)| path)
                    .collect(),
            ),
        };
        let choice = choose(&candidates, inspect_system_node, &layout, selection)?;
        let hardware =
            Self::open_checked(&layout, &choice.render, &choice.icd, Some(choice.drivers))?;
        // Recheck the retained node's association after opening the authorities.
        let again = node_sysfs(hardware.identity)?;
        if again.parent != hardware.sysfs_parent || display_pci(&again)? != choice.pci {
            return Err(unavailable("GPU identity changed during selection"));
        }
        Ok(hardware)
    }
    pub(crate) fn open(render: &Path, icd: &Path) -> Result<Self, WebError> {
        Self::open_checked(&Layout::system(), render, icd, None)
    }
    fn open_checked(
        layout: &Layout,
        render: &Path,
        icd: &Path,
        expected_drivers: Option<&[&str]>,
    ) -> Result<Self, WebError> {
        if render.parent() != Some(Path::new(DRI))
            || render
                .components()
                .any(|c| !matches!(c, Component::RootDir | Component::Normal(_)))
        {
            return Err(unavailable(
                "render authority must be an explicit /dev/dri/renderD node",
            ));
        }
        let name = render
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| unavailable("invalid render node name"))?;
        let render = File::from(
            rustix::fs::open(
                render,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let identity = NodeIdentity::from_metadata(&render.metadata()?, name)?;
        let node = node_sysfs(identity)?;
        let sysfs = File::from(
            rustix::fs::open(
                &node.parent,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let (catalog, relative) = layout
            .catalogs
            .iter()
            .find_map(|catalog| Some((catalog, icd.strip_prefix(catalog).ok()?)))
            .ok_or_else(|| unavailable("ICD must be an explicit system catalog file"))?;
        let (icd, driver) = open_icd(layout, catalog, relative, expected_drivers)?;
        let loader = runtime::open_system_loader(layout)?;
        let nvidia = nvidia::Nvidia::open(
            &node.parent,
            node.pci.as_ref().map(|pci| pci.address.as_str()),
        )?;
        let egl = nvidia_egl(layout, nvidia.is_some());
        let egl_vendor = egl.map(|library| {
            let vendor = serde_json::json!({
                "file_format_version": "1.0.0",
                "ICD": { "library_path": library },
            });
            sealed(c"wlr-egl-vendor", vendor.to_string().as_bytes())
        });
        let pci = display_pci(&node).map_or_else(|_| "non-PCI".to_owned(), |pci| pci.to_string());
        let description = format!(
            "{} {pci} ICD {} driver {} loader {}",
            identity.name(),
            catalog.join(relative).display(),
            driver.display(),
            loader.path.display()
        );
        Ok(Self {
            render,
            sysfs,
            icd,
            egl_vendor: egl_vendor.transpose()?,
            loader: loader.file,
            identity,
            sysfs_parent: node.parent,
            sysfs_render: node.render,
            pci_address: node.pci.map(|pci| pci.address),
            nvidia,
            description,
        })
    }
    /// Chosen node, GPU identity, ICD, driver and loader, for diagnostics.
    pub(crate) fn description(&self) -> &str {
        &self.description
    }
    /// This GPU with a driver that cannot start under `angle`.
    #[cfg(test)]
    pub(crate) fn with_broken_driver(mut self, angle: Angle) -> Self {
        let config = br#"{"file_format_version":"1.0.0","ICD":{"library_path":"/usr/lib/none.so","api_version":"1.3.0"}}"#;
        let config = sealed(c"wlr-broken-driver", config).unwrap();
        match angle {
            Angle::Gl => self.egl_vendor = Some(config),
            Angle::Vulkan => (self.egl_vendor, self.icd) = (None, config),
        }
        self
    }
    /// The interface ANGLE uses on the DMA-BUF frame path of this GPU.
    pub(crate) fn angle(&self) -> Angle {
        if self.egl_vendor.is_some() {
            Angle::Gl
        } else {
            Angle::Vulkan
        }
    }
    /// The render node the browser is confined to.
    pub(crate) fn render_node(&self) -> PathBuf {
        self.identity.path()
    }
    pub(crate) fn mount_runtime(
        &self,
        command: &mut Command,
        root: &Path,
    ) -> Result<Vec<File>, WebError> {
        runtime::mount(command, root, &self.loader)
    }
    pub(crate) fn mount(&self, command: &mut Command) -> Result<Vec<File>, WebError> {
        self.identity.verify(&self.render.metadata()?)?;
        let render = super::cef_session::high_file(self.render.try_clone()?)?;
        let sysfs = super::cef_session::high_file(self.sysfs.try_clone()?)?;
        let icd = super::cef_session::high_file(config_handoff(&self.icd)?)?;
        command
            .args(["--dir", "/dev/dri", "--dev-bind"])
            .arg(format!("/proc/self/fd/{}", render.as_raw_fd()))
            .arg(self.identity.path());
        command
            .args(["--dir", "/sys", "--ro-bind-fd"])
            .arg(sysfs.as_raw_fd().to_string())
            .arg(&self.sysfs_parent);
        command
            .args([
                "--dir",
                "/sys/dev/char",
                "--dir",
                "/sys/class/drm",
                "--symlink",
            ])
            .arg(&self.sysfs_render)
            .arg(format!("/sys/dev/char/226:{}", self.identity.minor));
        command
            .arg("--symlink")
            .arg(&self.sysfs_render)
            .arg(Path::new("/sys/class/drm").join(self.identity.name()));
        // Other drivers were measured without it and keep Chromium's view of them.
        if self.angle() == Angle::Gl
            && let Some(address) = &self.pci_address
        {
            list_on_pci_bus(command, &self.sysfs_parent, address);
        }
        command
            .args(["--dir", "/wlr-gpu", "--ro-bind-data"])
            .arg(icd.as_raw_fd().to_string())
            .arg(ICD_DEST);
        let mut files = vec![render, sysfs, icd];
        if let Some(vendor) = &self.egl_vendor {
            let vendor = super::cef_session::high_file(config_handoff(vendor)?)?;
            command
                .arg("--ro-bind-data")
                .arg(vendor.as_raw_fd().to_string())
                .args([EGL_VENDOR_DEST, "--setenv", EGL_VENDOR_ENV, EGL_VENDOR_DEST]);
            files.push(vendor);
        }
        if let Some(nvidia) = &self.nvidia {
            files.extend(nvidia.mount(command)?);
        }
        hardware_environment(command, self.identity);
        // bwrap dev-bind canonicalizes source paths. The retained O_PATH pins
        // inode reuse, but only the early helper guard verifies the mounted node.
        Ok(files)
    }
}

/// Lists the GPU on the sandbox's PCI bus, where Chromium looks for its vendor:
/// without it no workaround or exception of its GPU lists applies. The link leads to
/// the `device` directory, which is bound already, and shows nothing else (decision
/// `web/angle-gl-on-nvidia`).
fn list_on_pci_bus(command: &mut Command, device: &Path, address: &str) {
    command
        .args(["--dir", PCI_DEVICES, "--symlink"])
        .arg(device)
        .arg(Path::new(PCI_DEVICES).join(address));
}

/// Makes glibc return the heap the GPU driver frees: it compiles shaders at startup and
/// leaves tens of megabytes behind. Called in the zygote that no page process is
/// forked from; the environment would reach the page processes too, whose memory grows
/// with these settings. Only for ANGLE on GL, where it was measured.
#[cfg(target_env = "gnu")]
#[allow(unsafe_code, reason = "sets glibc's allocator parameters")]
pub(crate) fn return_driver_heap(arguments: &[String]) {
    const M_TRIM_THRESHOLD: std::ffi::c_int = -1;
    const M_MMAP_THRESHOLD: std::ffi::c_int = -3;
    const M_ARENA_MAX: std::ffi::c_int = -8;
    unsafe extern "C" {
        fn mallopt(parameter: std::ffi::c_int, value: std::ffi::c_int) -> std::ffi::c_int;
    }
    if !forks_gpu_process(arguments) || std::env::var_os(EGL_VENDOR_ENV).is_none() {
        return;
    }
    for (parameter, value) in [
        (M_MMAP_THRESHOLD, 128 * 1024),
        (M_TRIM_THRESHOLD, 128 * 1024),
        (M_ARENA_MAX, 1),
    ] {
        // SAFETY: glibc documents these parameters; the process has one thread yet.
        unsafe { mallopt(parameter, value) };
    }
}

/// Chromium forks the GPU process, and rarely a service process, from its zygote without
/// a sandbox of its own; the page processes come from the other one.
fn forks_gpu_process(arguments: &[String]) -> bool {
    let has = |flag: &str| arguments.iter().any(|argument| argument == flag);
    has("--type=zygote") && has("--no-zygote-sandbox")
}

/// The hardware profile's loader confinement: only the retained private ICD, no
/// implicit (host) layers, and the expected node identity for the helper guard.
/// Layers such as MESA device_select or anti_lag are not needed: the loader sees
/// one ICD and the sandbox one render node, so there is nothing to select.
fn hardware_environment(command: &mut Command, identity: NodeIdentity) {
    command
        .args([
            "--setenv",
            "VK_DRIVER_FILES",
            ICD_DEST,
            "--setenv",
            "VK_LOADER_LAYERS_DISABLE",
            "~implicit~",
            "--setenv",
            EXPECTED_NODE,
        ])
        .arg(identity.encode());
}

/// Optional hardware WebGL selection. The default admits any display GPU whose
/// vendor has a trusted system Vulkan ICD; lists narrow it, they are not code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuSelection {
    node: Option<PathBuf>,
    preferred: Option<PathBuf>,
    allow: Vec<PciMatch>,
    deny: Vec<PciMatch>,
}
impl GpuSelection {
    /// Comma-separated `vvvv:dddd` or `vvvv:*` PCI ids (hex); only these GPUs qualify.
    pub const ALLOW_SETTING: &'static str = "WLR_WEB_GPU_ALLOW";
    /// Comma-separated `vvvv:dddd` or `vvvv:*` PCI ids (hex) that never qualify.
    pub const DENY_SETTING: &'static str = "WLR_WEB_GPU_DENY";

    /// Reads the optional settings: [`wlr_host_env::drm::RENDER_NODE_SETTING`] (one
    /// explicit render node, no fallback to others), [`Self::ALLOW_SETTING`] and
    /// [`Self::DENY_SETTING`]. Absent settings give the default selection.
    ///
    /// # Errors
    /// A malformed setting; it is never ignored.
    pub fn from_env() -> Result<Self, WebError> {
        let list = |setting: &'static str| -> Result<Vec<PciMatch>, WebError> {
            match std::env::var(setting) {
                Ok(text) => PciMatch::parse_list(&text)
                    .map_err(|reason| unavailable(&format!("setting {setting}: {reason}"))),
                Err(std::env::VarError::NotPresent) => Ok(Vec::new()),
                Err(std::env::VarError::NotUnicode(_)) => {
                    Err(unavailable(&format!("setting {setting}: not UTF-8")))
                }
            }
        };
        Ok(Self {
            node: wlr_host_env::drm::preferred_render_node().map_err(sys_unavailable)?,
            preferred: None,
            allow: list(Self::ALLOW_SETTING)?,
            deny: list(Self::DENY_SETTING)?,
        })
    }
    /// Tries `node` (the render node of the GPU the process renders on) before the
    /// other discovered nodes. An explicit render node setting still decides alone,
    /// and the allow/deny lists still apply to `node`.
    #[must_use]
    pub fn prefer_render_node(mut self, node: PathBuf) -> Self {
        self.preferred = Some(node);
        self
    }
    /// Discovered nodes in ascending minor order, the preferred one moved first.
    fn order(&self, mut nodes: Vec<PathBuf>) -> Vec<PathBuf> {
        if let Some(index) = self
            .preferred
            .as_ref()
            .and_then(|preferred| nodes.iter().position(|node| node == preferred))
        {
            let preferred = nodes.remove(index);
            nodes.insert(0, preferred);
        }
        nodes
    }
    fn admits(&self, pci: PciId) -> Result<(), &'static str> {
        if self.deny.iter().any(|entry| entry.matches(pci)) {
            return Err("GPU is in the deny list");
        }
        if !self.allow.is_empty() && !self.allow.iter().any(|entry| entry.matches(pci)) {
            return Err("GPU is not in the allow list");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PciId {
    vendor: u16,
    device: u16,
}
impl std::fmt::Display for PciId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor, self.device)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PciMatch {
    vendor: u16,
    device: Option<u16>,
}
impl PciMatch {
    const MAX_ENTRIES: usize = 32;
    fn parse_list(text: &str) -> Result<Vec<Self>, &'static str> {
        let entries: Vec<&str> = text.split(',').map(str::trim).collect();
        if entries.len() > Self::MAX_ENTRIES {
            return Err("more than 32 entries");
        }
        entries.into_iter().map(Self::parse).collect()
    }
    fn parse(entry: &str) -> Result<Self, &'static str> {
        let hex = |text: &str| {
            (text.len() == 4 && text.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| u16::from_str_radix(text, 16).ok())
                .flatten()
        };
        let (vendor, device) = entry
            .split_once(':')
            .ok_or("entry must be vvvv:dddd or vvvv:*")?;
        Ok(Self {
            vendor: hex(vendor).ok_or("vendor must be 4 hex digits")?,
            device: match device {
                "*" => None,
                device => Some(hex(device).ok_or("device must be 4 hex digits or *")?),
            },
        })
    }
    fn matches(self, pci: PciId) -> bool {
        self.vendor == pci.vendor && self.device.is_none_or(|device| device == pci.device)
    }
}

const DRI: &str = wlr_host_env::drm::DRI_DIR;
/// Vulkan loader manifest catalogs that only root can change, in loader order.
const ICD_CATALOGS: [&str; 3] = [
    "/etc/vulkan/icd.d",
    "/usr/local/share/vulkan/icd.d",
    "/usr/share/vulkan/icd.d",
];
/// The sandbox projects only the host `/usr`; drivers and the loader must live there.
const SANDBOX_VISIBLE: &str = "/usr";
const MAX_CATALOG_ENTRIES: usize = 256;
/// Driver knowledge, not machine configuration: PCI vendor to the Vulkan driver
/// library basenames shipped by Mesa or the vendor, in preference order.
const VENDOR_DRIVERS: &[(u16, &[&str])] = &[
    (0x8086, &["libvulkan_intel.so", "libvulkan_intel_hasvk.so"]),
    (0x1002, &["libvulkan_radeon.so", "amdvlk64.so"]),
    (0x10de, &["libGLX_nvidia.so.0", "libvulkan_nouveau.so"]),
    (0x5143, &["libvulkan_freedreno.so"]),
    (0x1af4, &["libvulkan_virtio.so"]),
];

/// Where system Vulkan pieces are looked up; production is [`Layout::system`].
/// Tests use a private tree owned by their uid, since they cannot create root files.
pub(crate) struct Layout {
    catalogs: Vec<PathBuf>,
    libraries: Vec<PathBuf>,
    visible: PathBuf,
    owner: u32,
}
impl Layout {
    fn system() -> Self {
        Self {
            catalogs: ICD_CATALOGS.iter().map(PathBuf::from).collect(),
            libraries: system_library_dirs(),
            visible: PathBuf::from(SANDBOX_VISIBLE),
            owner: 0,
        }
    }
}

/// Distribution library directories for this architecture, most specific first:
/// Debian multiarch, then the 64-bit Fedora/openSUSE directory, then plain lib.
fn system_library_dirs() -> Vec<PathBuf> {
    let triplet = match std::env::consts::ARCH {
        "x86_64" => Some("x86_64-linux-gnu"),
        "aarch64" => Some("aarch64-linux-gnu"),
        "x86" => Some("i386-linux-gnu"),
        "arm" => Some("arm-linux-gnueabihf"),
        "riscv64" => Some("riscv64-linux-gnu"),
        "powerpc64" => Some("powerpc64le-linux-gnu"),
        _ => None,
    };
    let mut dirs = Vec::new();
    for prefix in ["/usr/lib", "/lib"] {
        if let Some(triplet) = triplet {
            dirs.push(Path::new(prefix).join(triplet));
        }
        if cfg!(target_pointer_width = "64") {
            dirs.push(PathBuf::from(format!("{prefix}64")));
        }
        dirs.push(PathBuf::from(prefix));
    }
    dirs
}

fn vendor_drivers(vendor: u16) -> Option<&'static [&'static str]> {
    VENDOR_DRIVERS
        .iter()
        .find_map(|(id, drivers)| (*id == vendor).then_some(*drivers))
}

#[derive(Debug)]
struct Choice {
    render: PathBuf,
    icd: PathBuf,
    pci: PciId,
    drivers: &'static [&'static str],
}

/// First qualifying candidate in the given (deterministic) order. Each refusal is
/// kept so the final error names why every node was not used.
fn choose(
    candidates: &[PathBuf],
    mut inspect: impl FnMut(&Path) -> Result<PciId, WebError>,
    layout: &Layout,
    selection: &GpuSelection,
) -> Result<Choice, WebError> {
    let mut refusals = Vec::new();
    for render in candidates {
        let qualified = inspect(render).and_then(|pci| {
            selection.admits(pci).map_err(unavailable)?;
            let drivers = vendor_drivers(pci.vendor).ok_or_else(|| {
                unavailable(&format!(
                    "no known Vulkan driver for PCI vendor {:04x}",
                    pci.vendor
                ))
            })?;
            let icd = find_icd(layout, drivers)?;
            Ok(Choice {
                render: render.clone(),
                icd,
                pci,
                drivers,
            })
        });
        match qualified {
            Ok(choice) => return Ok(choice),
            Err(error) => refusals.push(format!("{}: {}", render.display(), reason(&error))),
        }
    }
    if refusals.is_empty() {
        return Err(unavailable("no DRM render node"));
    }
    Err(unavailable(&format!(
        "no render node with a supported system Vulkan ICD ({})",
        refusals.join("; ")
    )))
}
fn reason(error: &WebError) -> String {
    match error {
        WebError::IsolationUnavailable(message) => message
            .strip_prefix("hardware WebGL: ")
            .unwrap_or(message)
            .to_owned(),
        other => other.to_string(),
    }
}
fn sys_unavailable(error: wlr_host_env::SysError) -> WebError {
    unavailable(&error.to_string())
}

fn inspect_system_node(path: &Path) -> Result<PciId, WebError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| unavailable("invalid render name"))?;
    let file = File::from(
        rustix::fs::open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    let identity = NodeIdentity::from_metadata(&file.metadata()?, name)?;
    display_pci(&node_sysfs(identity)?)
}
/// The node's sysfs device, verified by [`wlr_host_env::drm::render_node_sysfs`].
fn node_sysfs(identity: NodeIdentity) -> Result<wlr_host_env::drm::NodeSysfs, WebError> {
    wlr_host_env::drm::render_node_sysfs(&identity.name()).map_err(|error| match error {
        wlr_host_env::SysError::Untrusted { reason, .. } => unavailable(reason),
        other => sys_unavailable(other),
    })
}
/// The PCI identity of a display-class device (base class 0x03).
fn display_pci(node: &wlr_host_env::drm::NodeSysfs) -> Result<PciId, WebError> {
    let pci = node
        .pci
        .as_ref()
        .ok_or_else(|| unavailable("render node device is not on PCI"))?;
    if !pci.is_display() {
        return Err(unavailable(
            "render node device is not a display controller",
        ));
    }
    Ok(PciId {
        vendor: pci.vendor,
        device: pci.device,
    })
}

fn trusted_metadata(metadata: &Metadata, owner: u32) -> bool {
    metadata.uid() == owner && metadata.mode() & 0o022 == 0
}

/// A verified system shared object: the path as found (canonical directory plus
/// soname) and a retained read-only descriptor of its regular target file.
pub(crate) struct SystemLibrary {
    pub(crate) path: PathBuf,
    pub(crate) target: PathBuf,
    pub(crate) file: File,
}
enum Lookup {
    Found(SystemLibrary),
    Absent,
    /// A valid object for another architecture (multilib directories).
    Foreign,
}

/// Looks up `name` in one canonical, sandbox-visible library directory. The
/// directory must be trusted; soname links may resolve only beneath it.
fn library_in(layout: &Layout, dir: &Path, name: &str) -> Result<Lookup, WebError> {
    let root = File::from(
        rustix::fs::open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    if !trusted_metadata(&root.metadata()?, layout.owner) {
        return Err(unavailable("writable system library directory"));
    }
    let candidate = dir.join(name);
    match std::fs::symlink_metadata(&candidate) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Lookup::Absent),
        Err(error) => return Err(error.into()),
    }
    let target = candidate.canonicalize()?;
    let relative = target
        .strip_prefix(dir)
        .map_err(|_| unavailable("library escaped system library root"))?;
    let file = File::from(
        rustix::fs::openat2(
            &root,
            relative,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(std::io::Error::from)?,
    );
    let metadata = file.metadata()?;
    if !metadata.is_file() || !trusted_metadata(&metadata, layout.owner) {
        return Err(unavailable("library is not a trusted regular file"));
    }
    if !elf_for_host(&file)? {
        return Ok(Lookup::Foreign);
    }
    Ok(Lookup::Found(SystemLibrary {
        path: candidate,
        target,
        file,
    }))
}
/// Searches the distribution library directories in order, like the dynamic
/// loader's default paths. The first trusted object for this architecture wins.
pub(crate) fn find_library(layout: &Layout, name: &str) -> Result<Option<SystemLibrary>, WebError> {
    if !valid_basename(name) {
        return Err(unavailable("library must be a system basename"));
    }
    let mut seen = Vec::new();
    for dir in &layout.libraries {
        let dir = match dir.canonicalize() {
            Ok(dir) => dir,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        // /lib64 -> usr/lib and similar aliases are searched once; a directory
        // outside /usr (non-merged /lib) is invisible inside the sandbox.
        if seen.contains(&dir) || !dir.starts_with(&layout.visible) {
            continue;
        }
        if let Lookup::Found(library) = library_in(layout, &dir, name)? {
            return Ok(Some(library));
        }
        seen.push(dir);
    }
    Ok(None)
}
/// Resolves an ICD `library_path`: a basename is searched like the loader does,
/// an absolute path is admitted only beneath the sandbox-visible tree.
fn driver_library(layout: &Layout, library: &str) -> Result<Option<SystemLibrary>, WebError> {
    if !library.contains('/') {
        return find_library(layout, library);
    }
    let path = Path::new(library);
    let normal = path.is_absolute()
        && library.len() <= 256
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(unavailable("invalid ICD library path"));
    };
    if !normal || !valid_basename(name) {
        return Err(unavailable("invalid ICD library path"));
    }
    let dir = dir.canonicalize()?;
    if !dir.starts_with(&layout.visible) {
        return Err(unavailable("ICD library outside the sandbox-visible /usr"));
    }
    match library_in(layout, &dir, name)? {
        Lookup::Found(library) => Ok(Some(library)),
        Lookup::Absent => Err(unavailable("ICD library missing")),
        Lookup::Foreign => Ok(None),
    }
}
fn valid_basename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
/// ELF identification of this process: class, byte order and machine. A foreign
/// object (the 32-bit copy in multilib /usr/lib) is skipped, a non-ELF refused.
fn elf_for_host(file: &File) -> Result<bool, WebError> {
    use std::os::unix::fs::FileExt;
    let mut header = [0; 20];
    file.read_exact_at(&mut header, 0)
        .map_err(|_| unavailable("system library is not an ELF object"))?;
    if header[..4] != *b"\x7fELF" {
        return Err(unavailable("system library is not an ELF object"));
    }
    let class = if cfg!(target_pointer_width = "64") {
        2
    } else {
        1
    };
    let data = if cfg!(target_endian = "little") { 1 } else { 2 };
    let machine = if data == 1 {
        u16::from_le_bytes([header[18], header[19]])
    } else {
        u16::from_be_bytes([header[18], header[19]])
    };
    let expected = match std::env::consts::ARCH {
        "x86_64" => Some(62),
        "aarch64" => Some(183),
        "x86" => Some(3),
        "arm" => Some(40),
        "riscv64" => Some(243),
        "powerpc64" => Some(21),
        _ => None,
    };
    Ok(header[4] == class
        && header[5] == data
        && expected.is_none_or(|expected| machine == expected))
}

/// Opens a trusted catalog directory; a missing or untrusted one is skipped.
fn open_catalog(layout: &Layout, catalog: &Path) -> Result<Option<File>, WebError> {
    let root = match rustix::fs::open(
        catalog,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(root) => File::from(root),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    Ok(trusted_metadata(&root.metadata()?, layout.owner).then_some(root))
}
/// One bounded, trusted, regular manifest file directly in the catalog.
fn read_manifest(root: &File, relative: &Path, owner: u32) -> Result<serde_json::Value, WebError> {
    if relative.components().count() != 1
        || relative.extension().and_then(|e| e.to_str()) != Some("json")
        || relative.as_os_str().len() > 128
        || !matches!(relative.components().next(), Some(Component::Normal(_)))
    {
        return Err(unavailable("invalid system ICD entry"));
    }
    let mut file = File::from(
        rustix::fs::openat2(
            root,
            relative,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(std::io::Error::from)?,
    );
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_ICD || !trusted_metadata(&metadata, owner) {
        return Err(unavailable("ICD must be a bounded trusted regular file"));
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_ICD + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ICD {
        return Err(unavailable("ICD grew beyond budget"));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| unavailable("malformed system ICD JSON"))?;
    if !matches!(
        value["file_format_version"].as_str(),
        Some("1.0.0" | "1.0.1")
    ) || value["ICD"]["api_version"]
        .as_str()
        .is_none_or(|v| v.len() > 64)
    {
        return Err(unavailable("unsupported ICD envelope"));
    }
    Ok(value)
}
fn manifest_library(value: &serde_json::Value) -> Result<&str, WebError> {
    value["ICD"]["library_path"]
        .as_str()
        .filter(|library| !library.is_empty() && library.len() <= 256)
        .ok_or_else(|| unavailable("ICD library_path missing"))
}
fn library_basename(library: &str) -> &str {
    library.rsplit('/').next().unwrap_or(library)
}

/// The first system manifest, by driver preference, then catalog order, then
/// file name, whose driver library is trusted and built for this architecture.
/// Unrelated or unusable manifests are skipped; they are never mounted.
fn find_icd(layout: &Layout, drivers: &[&str]) -> Result<PathBuf, WebError> {
    for driver in drivers {
        for catalog in &layout.catalogs {
            let Some(root) = open_catalog(layout, catalog)? else {
                continue;
            };
            let mut names = Vec::new();
            for (index, entry) in std::fs::read_dir(catalog)?.enumerate() {
                if index >= MAX_CATALOG_ENTRIES {
                    return Err(unavailable("ICD catalog entry budget exceeded"));
                }
                let name = entry?.file_name();
                if Path::new(&name).extension().is_some_and(|e| e == "json") {
                    names.push(name);
                }
            }
            names.sort();
            for name in names {
                let Ok(value) = read_manifest(&root, Path::new(&name), layout.owner) else {
                    continue;
                };
                let Ok(library) = manifest_library(&value) else {
                    continue;
                };
                if library_basename(library) != *driver {
                    continue;
                }
                if let Ok(Some(_)) = driver_library(layout, library) {
                    return Ok(catalog.join(name));
                }
            }
        }
    }
    Err(unavailable(&format!(
        "no trusted system Vulkan ICD for {}",
        drivers.join(" or ")
    )))
}

/// Retains a private sealed copy of one manifest naming its verified absolute
/// driver; returns it with that driver path.
fn open_icd(
    layout: &Layout,
    catalog: &Path,
    relative: &Path,
    expected_drivers: Option<&[&str]>,
) -> Result<(File, PathBuf), WebError> {
    let root = open_catalog(layout, catalog)?
        .ok_or_else(|| unavailable("system ICD catalog must be trusted and present"))?;
    let mut value = read_manifest(&root, relative, layout.owner)?;
    let library = manifest_library(&value)?;
    if expected_drivers.is_some_and(|drivers| !drivers.contains(&library_basename(library))) {
        return Err(unavailable(
            "automatic policy requires the vendor's system ICD library",
        ));
    }
    let library = driver_library(layout, library)?
        .ok_or_else(|| unavailable("ICD library is not built for this architecture"))?;
    // A basename would be searched using LD_LIBRARY_PATH=/runtime by the Vulkan
    // loader. Retain a private sealed JSON naming the verified absolute system
    // library instead; never mutate the root-owned original ICD.
    let driver = library.target;
    value["ICD"]["library_path"] = serde_json::Value::String(
        driver
            .to_str()
            .ok_or_else(|| unavailable("system driver path is not UTF8"))?
            .to_owned(),
    );
    let bytes = serde_json::to_vec(&value).map_err(|_| unavailable("serialize private ICD"))?;
    if bytes.len() as u64 > MAX_ICD {
        return Err(unavailable("rewritten ICD exceeds budget"));
    }
    Ok((sealed(c"wlr-hardware-icd", &bytes)?, driver))
}

/// A private loader configuration that nobody can change after this call.
fn sealed(name: &std::ffi::CStr, bytes: &[u8]) -> Result<File, WebError> {
    let mut retained = File::from(
        rustix::fs::memfd_create(
            name,
            rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
        )
        .map_err(std::io::Error::from)?,
    );
    retained.write_all(bytes)?;
    rustix::fs::fcntl_add_seals(
        &retained,
        rustix::fs::SealFlags::WRITE
            | rustix::fs::SealFlags::GROW
            | rustix::fs::SealFlags::SHRINK
            | rustix::fs::SealFlags::SEAL,
    )
    .map_err(std::io::Error::from)?;
    // Read-only description of the same fully sealed inode; no shared-cursor
    // mutation is needed by config/recovery or bwrap's fd mount.
    Ok(File::from(
        rustix::fs::open(
            format!("/proc/self/fd/{}", retained.as_raw_fd()),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    ))
}

/// The bundled SwiftShader ICD inside the projected runtime; the only Vulkan
/// driver the software profile's loader may enumerate.
pub(crate) const SOFTWARE_ICD: &str = "/runtime/vk_swiftshader_icd.json";

/// The software (SwiftShader) profile's sandbox projection.
///
/// ANGLE opens `libvulkan.so.1` from its own module directory (`/runtime`), not
/// through the library search path; without the loader there the GPU process
/// cannot initialise and Chromium restarts it until the helper fails. The profile
/// therefore uses the same fixed runtime projection as hardware, with the system
/// loader retained read-only, and confines that loader to the bundled SwiftShader
/// ICD with implicit (host) layers disabled.
#[derive(Debug)]
pub(crate) struct SoftwareRenderer {
    loader: File,
}
impl SoftwareRenderer {
    /// Retains the verified system Vulkan loader.
    ///
    /// # Errors
    /// The loader is missing, untrusted or oversized: the software renderer
    /// cannot run, which is reported instead of a GPU process that never starts.
    pub(crate) fn open_system() -> Result<Self, WebError> {
        Self::open(&Layout::system())
    }
    fn open(layout: &Layout) -> Result<Self, WebError> {
        runtime::open_system_loader(layout)
            .map(|loader| Self {
                loader: loader.file,
            })
            .map_err(|error| {
                WebError::IsolationUnavailable(format!("software renderer: {}", reason(&error)))
            })
    }
    /// A renderer retaining an arbitrary fixture loader, for command tests.
    #[cfg(test)]
    pub(crate) fn with_loader(loader: File) -> Self {
        Self { loader }
    }
    /// Projects the runtime with the loader and sets the loader confinement.
    pub(crate) fn mount(&self, command: &mut Command, root: &Path) -> Result<Vec<File>, WebError> {
        let files = runtime::mount(command, root, &self.loader)?;
        software_environment(command);
        Ok(files)
    }
}
fn software_environment(command: &mut Command) {
    command.args([
        "--setenv",
        "VK_DRIVER_FILES",
        SOFTWARE_ICD,
        "--setenv",
        "VK_LOADER_LAYERS_DISABLE",
        "~implicit~",
    ]);
}

/// bwrap --ro-bind-data consumes the input offset. Reopening our owned sealed
/// inode gives each launch/recovery its own read-only OFD at0. try_clone would
/// share an offset and could mount an empty/truncated ICD after another launch.
fn config_handoff(retained: &File) -> Result<File, WebError> {
    Ok(File::from(
        rustix::fs::open(
            format!("/proc/self/fd/{}", retained.as_raw_fd()),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    ))
}

fn validate_entry(
    arguments: &[String],
    expected: Option<&str>,
    driver: Option<&str>,
) -> Result<Option<NodeIdentity>, WebError> {
    if arguments.iter().any(|a| {
        matches!(
            a.as_str(),
            "--no-sandbox"
                | "--disable-gpu-sandbox"
                | "--ignore-gpu-blocklist"
                | "--enable-unsafe-swiftshader"
                | "--in-process-gpu"
        )
    }) {
        return Err(unavailable("forbidden hardware sandbox bypass"));
    }
    let subprocess = arguments.iter().any(|a| a.starts_with("--type="));
    let path = crate::cef_gpu_frames::PATH_ARG;
    let accelerated = arguments.iter().any(|arg| arg == path);
    if !subprocess {
        let flags = BrowserProfile::select(Angle::of_launch(arguments), expected.is_some()).flags();
        let is_profile_flag = |arg: &str| {
            let name = arg.split('=').next().unwrap_or(arg);
            [
                HARDWARE_FLAGS.as_slice(),
                ACCELERATED_FLAGS.as_slice(),
                ACCELERATED_GL_FLAGS.as_slice(),
                CPU_FLAGS.as_slice(),
                &[path],
            ]
            .into_iter()
            .flatten()
            .any(|flag| flag.split('=').next() == Some(name))
        };
        if (accelerated && expected.is_none())
            || flags
                .iter()
                .any(|flag| arguments.iter().filter(|arg| arg.as_str() == *flag).count() != 1)
            || arguments
                .iter()
                .any(|arg| is_profile_flag(arg) && !flags.contains(&arg.as_str()) && arg != path)
            || arguments.iter().filter(|arg| arg.as_str() == path).count() > 1
        {
            return Err(unavailable("incoherent CEF launch flags"));
        }
    }
    let Some(expected) = expected else {
        // Without a hardware identity only the bundled SwiftShader ICD is admitted.
        if driver.is_some_and(|driver| driver != SOFTWARE_ICD)
            || arguments.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--use-angle=vulkan" | ANGLE_GL | "--disable-software-rasterizer"
                )
            })
        {
            return Err(unavailable(
                "hardware flags/environment missing identity guard",
            ));
        }
        return Ok(None);
    };
    let identity = NodeIdentity::decode(expected)?;
    if driver != Some(ICD_DEST) {
        return Err(unavailable(
            "hardware loader must use the retained private ICD",
        ));
    }
    Ok(Some(identity))
}
/// Runs before loading libcef. Text is private expected metadata, never a retry,
/// ownership or hardware-rendering certificate; actual mounted stat must agree.
pub(crate) fn verify_entry(arguments: &[String]) -> Result<Option<NodeIdentity>, WebError> {
    let expected = std::env::var(EXPECTED_NODE)
        .map(Some)
        .or_else(|error| match error {
            std::env::VarError::NotPresent => Ok(None),
            _ => Err(unavailable("nonUTF8 expected render identity")),
        })?;
    let driver = std::env::var("VK_DRIVER_FILES")
        .map(Some)
        .or_else(|error| match error {
            std::env::VarError::NotPresent => Ok(None),
            _ => Err(unavailable("nonUTF8 driver policy")),
        })?;
    let identity = validate_entry(arguments, expected.as_deref(), driver.as_deref())?;
    if let Some(identity) = identity {
        identity.verify(&std::fs::symlink_metadata(identity.path())?)?;
        let icd = std::fs::symlink_metadata(ICD_DEST)?;
        if !icd.is_file() || icd.len() > MAX_ICD {
            return Err(unavailable("retained sandbox ICD missing/malformed"));
        }
    }
    Ok(identity)
}

#[cfg(test)]
#[path = "cef_gpu_tests.rs"]
mod tests;

#[path = "cef_gpu_runtime.rs"]
mod runtime;

#[path = "cef_gpu_nvidia.rs"]
mod nvidia;
