//! DRM render nodes (`/dev/dri/renderD*`) verified as kernel character devices.
//!
//! Choice order: the explicit [`RENDER_NODE_SETTING`] if set, otherwise the
//! lowest render minor. Directory order never decides. [`render_node_for_gpu`]
//! finds the node of the GPU a graphics API renders on, through its PCI device in
//! sysfs, so one process can use one GPU for every consumer.

use std::path::{Path, PathBuf};

use crate::SysError;

/// Directory of DRM device nodes.
pub const DRI_DIR: &str = "/dev/dri";
/// Environment setting naming the preferred render node, e.g. `/dev/dri/renderD129`.
pub const RENDER_NODE_SETTING: &str = "WLR_RENDER_NODE";
/// Entries read from the DRM directory before refusing.
pub const MAX_DRI_ENTRIES: usize = 64;
#[cfg(target_os = "linux")]
const DRM_MAJOR: u32 = 226;
const FIRST_RENDER_MINOR: u32 = 128;
/// What [`SysError::Unsupported`] names outside Linux: the node lookups below
/// answer "unsupported", never "this system has no render node".
const DRM: &str = "DRM render nodes";

/// The render minor of a canonical `renderD<minor>` name (no leading zeros, >= 128).
pub fn render_minor(name: &str) -> Option<u32> {
    name.strip_prefix("renderD")
        .and_then(|digits| digits.parse::<u32>().ok())
        .filter(|minor| *minor >= FIRST_RENDER_MINOR && name == format!("renderD{minor}"))
}

/// Canonical render node paths in `dri`, sorted by minor. Only names are read:
/// callers verify each node they use ([`verify_metadata`] or [`verify_node`]).
///
/// # Errors
/// More than [`MAX_DRI_ENTRIES`] entries, a non-UTF-8 name or a `renderD*` entry
/// that is not canonical fail closed.
pub fn render_node_paths(dri: &Path) -> Result<Vec<(u32, PathBuf)>, SysError> {
    let mut nodes = Vec::new();
    let entries = std::fs::read_dir(dri).map_err(|e| SysError::io(dri, e))?;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DRI_ENTRIES {
            return Err(SysError::Untrusted {
                path: dri.to_owned(),
                reason: "DRM directory entry budget exceeded",
            });
        }
        let entry = entry.map_err(|e| SysError::io(dri, e))?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .filter(|name| name.len() <= 128)
            .ok_or_else(|| SysError::Untrusted {
                path: entry.path(),
                reason: "invalid DRM entry name",
            })?;
        if !name.starts_with("renderD") {
            continue;
        }
        let minor = render_minor(name).ok_or_else(|| SysError::Untrusted {
            path: entry.path(),
            reason: "noncanonical DRM render entry",
        })?;
        nodes.push((minor, entry.path()));
    }
    nodes.sort_unstable_by_key(|(minor, _)| *minor);
    Ok(nodes)
}

/// Checks that `metadata` (from `lstat`, never following a link) is the DRM
/// render character device named `name`, and returns its minor.
///
/// # Errors
/// A noncanonical name, a non-character file or a foreign device number.
#[cfg(target_os = "linux")]
pub fn verify_metadata(metadata: &std::fs::Metadata, name: &str) -> Result<u32, SysError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let minor = render_minor(name).ok_or_else(|| SysError::Untrusted {
        path: PathBuf::from(name),
        reason: "expected canonical renderD minor name",
    })?;
    if !metadata.file_type().is_char_device()
        || rustix::fs::major(metadata.rdev()) != DRM_MAJOR
        || rustix::fs::minor(metadata.rdev()) != minor
    {
        return Err(SysError::Untrusted {
            path: PathBuf::from(name),
            reason: "render node character device/DRM rdev mismatch",
        });
    }
    Ok(minor)
}

/// Verifies one explicit render node path: directly in [`DRI_DIR`], canonical
/// name, not a symlink, the matching DRM character device.
///
/// # Errors
/// Any violation, or the path does not exist.
pub fn verify_node(path: &Path) -> Result<u32, SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|_| path.parent() == Some(Path::new(DRI_DIR)))
        .ok_or_else(|| SysError::Untrusted {
            path: path.to_owned(),
            reason: "render node must be /dev/dri/renderD<minor>",
        })?;
    #[cfg(target_os = "linux")]
    {
        let metadata = std::fs::symlink_metadata(path).map_err(|e| SysError::io(path, e))?;
        verify_metadata(&metadata, name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = name;
        Err(SysError::Unsupported(DRM))
    }
}

/// The explicit render node setting, syntactically checked (not yet verified).
///
/// # Errors
/// A set but empty, relative or non-`/dev/dri/renderD<minor>` value.
pub fn preferred_render_node() -> Result<Option<PathBuf>, SysError> {
    parse_setting(std::env::var_os(RENDER_NODE_SETTING))
}

fn parse_setting(value: Option<std::ffi::OsString>) -> Result<Option<PathBuf>, SysError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    let canonical = path.parent() == Some(Path::new(DRI_DIR))
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(render_minor)
            .is_some();
    if !canonical {
        return Err(SysError::InvalidSetting {
            setting: RENDER_NODE_SETTING,
            reason: "must be /dev/dri/renderD<minor>",
        });
    }
    Ok(Some(path))
}

/// The render node to use: the verified explicit setting, otherwise the lowest
/// verified render minor; `None` when the system has no render node.
///
/// # Errors
/// A malformed or unverifiable explicit setting (no fallback to discovery), or a
/// render entry that fails verification.
pub fn select_render_node() -> Result<Option<PathBuf>, SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    if let Some(path) = preferred_render_node()? {
        verify_node(&path)?;
        return Ok(Some(path));
    }
    let nodes = match render_node_paths(Path::new(DRI_DIR)) {
        Ok(nodes) => nodes,
        Err(SysError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    match nodes.into_iter().next() {
        Some((_, path)) => {
            verify_node(&path)?;
            Ok(Some(path))
        }
        None => Ok(None),
    }
}

/// Root of the kernel sysfs tree.
pub const SYS_DIR: &str = "/sys";
/// Bytes read from one sysfs attribute (`0xcccccc\n` needs 9).
const MAX_SYSFS_ATTRIBUTE: u64 = 32;
/// Bounds on a render node's sysfs device path below the sysfs root.
const MAX_SYSFS_PATH: usize = 1024;
const MAX_SYSFS_DEPTH: usize = 30;
/// PCI base class of display controllers (VGA, XGA, 3D, other display).
const PCI_CLASS_DISPLAY: u32 = 0x03;

/// A GPU as a graphics API reports it, for finding its render node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuIdentity {
    /// PCI address `dddd:bb:dd.f` (Vulkan `VK_EXT_pci_bus_info`), when reported.
    pub pci_address: Option<String>,
    /// PCI vendor id (Vulkan `vendorID`).
    pub vendor: u32,
    /// PCI device id (Vulkan `deviceID`).
    pub device: u32,
}

/// How [`render_node_for_gpu`] matched the GPU to its render node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeMatch {
    /// The node's PCI device has the reported PCI address (and ids).
    PciAddress,
    /// No address was reported; exactly one node has the reported vendor:device.
    PciIds,
}

/// A render node's device in sysfs, as [`render_node_sysfs`] verified it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSysfs {
    /// Canonical `.../drm/renderD<minor>` directory beneath `/sys/devices`.
    pub render: PathBuf,
    /// The device owning the node: the parent of the `drm` directory.
    pub parent: PathBuf,
    /// The PCI identity, when the parent is named as a PCI address.
    pub pci: Option<PciDevice>,
}

/// Kernel PCI identity of a render node's device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PciDevice {
    /// PCI address `dddd:bb:dd.f`, lowercase as sysfs names it.
    pub address: String,
    /// PCI vendor id.
    pub vendor: u16,
    /// PCI device id.
    pub device: u16,
    /// 24-bit class code: base class, subclass, programming interface.
    pub class: u32,
}
impl PciDevice {
    /// Base class 0x03: a display controller of any subclass (VGA, 3D, other).
    #[must_use]
    pub fn is_display(&self) -> bool {
        self.class >> 16 == PCI_CLASS_DISPLAY
    }
}

/// The render node of the GPU a graphics API renders on, verified as a DRM
/// character device.
///
/// # Errors
/// No node or several nodes match, the reported address and ids disagree with
/// sysfs, or sysfs/`/dev/dri` refuse inspection; callers fall back to
/// [`select_render_node`] and report this reason.
pub fn render_node_for_gpu(gpu: &GpuIdentity) -> Result<(PathBuf, NodeMatch), SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    let (path, by) = match_gpu(Path::new(SYS_DIR), Path::new(DRI_DIR), gpu)?;
    verify_node(&path)?;
    Ok((path, by))
}

/// The PCI address (`dddd:bb:dd.f`) of an explicit render node; `None` for a GPU
/// that is not on PCI.
///
/// # Errors
/// The node is not a canonical render node or sysfs refuses inspection.
pub fn pci_address_of_node(node: &Path) -> Result<Option<String>, SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    let name = node
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| SysError::Untrusted {
            path: node.to_owned(),
            reason: "render node must be /dev/dri/renderD<minor>",
        })?;
    Ok(node_sysfs(Path::new(SYS_DIR), name)?
        .pci
        .map(|pci| pci.address))
}

/// The kernel driver that owns an explicit render node (`i915`, `amdgpu`,
/// `nvidia`, …).
///
/// # Errors
/// The node is not a canonical render node, or its device has no readable driver.
pub fn driver_of_node(node: &Path) -> Result<String, SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    driver_of(Path::new(SYS_DIR), node)
}

fn driver_of(sys: &Path, node: &Path) -> Result<String, SysError> {
    let name = node
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| SysError::Untrusted {
            path: node.to_owned(),
            reason: "render node must be /dev/dri/renderD<minor>",
        })?;
    let link = node_sysfs(sys, name)?.parent.join("driver");
    let target = std::fs::read_link(&link).map_err(|source| SysError::Io {
        path: link.clone(),
        source,
    })?;
    target
        .file_name()
        .and_then(|driver| driver.to_str())
        .map(str::to_owned)
        .ok_or(SysError::Untrusted {
            path: link,
            reason: "driver link has no name",
        })
}

/// The sysfs device of render node `name` (`renderD<minor>`) and its PCI identity.
/// Callers verify the node itself ([`verify_metadata`] or [`verify_node`]).
///
/// # Errors
/// Unsupported outside Linux; a noncanonical name, a class/character link
/// mismatch, a path outside `/sys/devices` or a malformed PCI attribute.
pub fn render_node_sysfs(name: &str) -> Result<NodeSysfs, SysError> {
    if cfg!(not(target_os = "linux")) {
        return Err(SysError::Unsupported(DRM));
    }
    node_sysfs(Path::new(SYS_DIR), name)
}

fn match_gpu(sys: &Path, dri: &Path, gpu: &GpuIdentity) -> Result<(PathBuf, NodeMatch), SysError> {
    let devices = render_node_paths(dri)?
        .into_iter()
        .map(|(minor, path)| Ok((path, node_sysfs(sys, &format!("renderD{minor}"))?.pci)))
        .collect::<Result<Vec<_>, SysError>>()?;
    let ids = |pci: &PciDevice| {
        u32::from(pci.vendor) == gpu.vendor && u32::from(pci.device) == gpu.device
    };
    let not_found = |what: String| SysError::NotFound {
        name: what,
        searched: sys.join("class/drm").display().to_string(),
    };
    if let Some(address) = &gpu.pci_address {
        let address = address.to_ascii_lowercase();
        let (path, pci) = devices
            .into_iter()
            .find_map(|(path, pci)| Some((path, pci.filter(|pci| pci.address == address)?)))
            .ok_or_else(|| not_found(format!("render node of PCI device {address}")))?;
        if !pci.is_display() {
            return Err(SysError::Untrusted {
                path,
                reason: "render node device is not a display controller",
            });
        }
        if !ids(&pci) {
            return Err(SysError::Untrusted {
                path,
                reason: "PCI vendor:device differs from the adapter at this address",
            });
        }
        return Ok((path, NodeMatch::PciAddress));
    }
    let mut matching = devices
        .into_iter()
        .filter(|(_, pci)| pci.as_ref().is_some_and(|pci| pci.is_display() && ids(pci)));
    let first = matching.next().ok_or_else(|| {
        not_found(format!(
            "render node of PCI {:04x}:{:04x}",
            gpu.vendor, gpu.device
        ))
    })?;
    if matching.next().is_some() {
        return Err(SysError::Untrusted {
            path: first.0,
            reason: "several render nodes share the PCI vendor:device and no PCI address was reported",
        });
    }
    Ok((first.0, NodeMatch::PciIds))
}

/// Resolves `class/drm/<name>` and `dev/char/226:<minor>` under the sysfs root
/// `sys` to one bounded device directory `<sys>/devices/.../<parent>/drm/<name>`;
/// `<sys>/devices` must be a real directory, not a link. A parent named as a PCI
/// address is the node's PCI device and must carry kernel-formatted ids and class.
fn node_sysfs(sys: &Path, name: &str) -> Result<NodeSysfs, SysError> {
    let untrusted = |path: &Path, reason| SysError::Untrusted {
        path: path.to_owned(),
        reason,
    };
    let minor = render_minor(name)
        .ok_or_else(|| untrusted(Path::new(name), "expected canonical renderD minor name"))?;
    let canonical = |link: PathBuf| link.canonicalize().map_err(|e| SysError::io(link, e));
    let sys = canonical(sys.to_owned())?;
    let devices = sys.join("devices");
    let metadata = std::fs::symlink_metadata(&devices).map_err(|e| SysError::io(&devices, e))?;
    if !metadata.is_dir() {
        return Err(untrusted(&devices, "sysfs devices is not a directory"));
    }
    let render = canonical(sys.join("class/drm").join(name))?;
    let character = canonical(sys.join(format!("dev/char/226:{minor}")))?;
    let below = render.strip_prefix(&devices).ok();
    let bounded = below.is_some_and(|below| {
        below.as_os_str().len() <= MAX_SYSFS_PATH && below.components().count() <= MAX_SYSFS_DEPTH
    });
    let drm = render
        .parent()
        .filter(|drm| drm.file_name() == Some("drm".as_ref()));
    let parent = drm
        .and_then(Path::parent)
        .filter(|parent| parent.starts_with(&devices) && *parent != devices.as_path());
    let (Some(parent), true) = (
        parent,
        render == character && bounded && render.file_name() == Some(name.as_ref()),
    ) else {
        return Err(untrusted(
            &render,
            "DRM class/character sysfs association mismatch",
        ));
    };
    let pci = match parent.file_name().and_then(|name| name.to_str()) {
        Some(address) if is_pci_address(address) => Some(PciDevice {
            address: address.to_owned(),
            vendor: pci_id(&parent.join("vendor"))?,
            device: pci_id(&parent.join("device"))?,
            class: hex_attribute(&parent.join("class"), 6)?,
        }),
        _ => None,
    };
    Ok(NodeSysfs {
        parent: parent.to_owned(),
        render,
        pci,
    })
}

fn pci_id(path: &Path) -> Result<u16, SysError> {
    // Four hex digits always fit.
    hex_attribute(path, 4).map(|id| u16::try_from(id).expect("four hex digits"))
}

/// `dddd:bb:dd.f` in lowercase hex, as sysfs names PCI devices.
fn is_pci_address(text: &str) -> bool {
    let bytes = text.as_bytes();
    let hex = |range: std::ops::Range<usize>| {
        bytes[range]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
    };
    bytes.len() == 12
        && bytes[4] == b':'
        && bytes[7] == b':'
        && bytes[10] == b'.'
        && hex(0..4)
        && hex(5..7)
        && hex(8..10)
        && (b'0'..=b'7').contains(&bytes[11])
}

/// A bounded `0x<digits hex digits>\n` sysfs attribute (the kernel's fixed
/// width) that is a regular file, not a link.
fn hex_attribute(path: &Path, digits: usize) -> Result<u32, SysError> {
    use std::io::Read;
    let malformed = || SysError::Untrusted {
        path: path.to_owned(),
        reason: "malformed PCI attribute",
    };
    let metadata = std::fs::symlink_metadata(path).map_err(|e| SysError::io(path, e))?;
    if !metadata.is_file() {
        return Err(malformed());
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_SYSFS_ATTRIBUTE).read_to_string(&mut text))
        .map_err(|e| SysError::io(path, e))?;
    text.strip_prefix("0x")
        .and_then(|rest| rest.strip_suffix('\n'))
        .filter(|hex| hex.len() == digits && hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .ok_or_else(malformed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_canonical_minors_from_128() {
        assert_eq!(render_minor("renderD128"), Some(128));
        assert_eq!(render_minor("renderD129"), Some(129));
        for name in [
            "renderD127",
            "renderD0128",
            "renderD",
            "renderD+128",
            "card0",
            "renderD4294967296",
        ] {
            assert_eq!(render_minor(name), None, "{name}");
        }
    }

    #[test]
    fn enumeration_sorts_by_minor_and_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "wlr-host-env-dri-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        assert!(render_node_paths(&dir).unwrap().is_empty());
        for name in ["card1", "renderD130", "renderD128", "by-path"] {
            std::fs::write(dir.join(name), []).unwrap();
        }
        assert_eq!(
            render_node_paths(&dir).unwrap(),
            [(128, dir.join("renderD128")), (130, dir.join("renderD130"))]
        );
        std::fs::write(dir.join("renderD0129"), []).unwrap();
        assert!(render_node_paths(&dir).is_err());
        std::fs::remove_file(dir.join("renderD0129")).unwrap();
        for index in 0..MAX_DRI_ENTRIES {
            std::fs::write(dir.join(format!("x{index}")), []).unwrap();
        }
        assert!(render_node_paths(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn explicit_setting_is_a_canonical_dri_path() {
        assert_eq!(parse_setting(None).unwrap(), None);
        assert_eq!(
            parse_setting(Some("/dev/dri/renderD129".into())).unwrap(),
            Some(PathBuf::from("/dev/dri/renderD129"))
        );
        for bad in [
            "",
            "renderD128",
            "/dev/dri/card1",
            "/dev/dri/../dri/renderD128",
            "/tmp/renderD128",
            "/dev/dri/renderD0128",
        ] {
            assert!(parse_setting(Some(bad.into())).is_err(), "{bad}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreign_and_regular_files_are_not_render_nodes() {
        let null = std::fs::symlink_metadata("/dev/null").unwrap();
        assert!(verify_metadata(&null, "renderD128").is_err());
        let this = std::fs::symlink_metadata(file!()).ok();
        if let Some(regular) = this {
            assert!(verify_metadata(&regular, "renderD128").is_err());
        }
        for path in ["/dev/null", "/dev/dri/../null", "/tmp/renderD128"] {
            assert!(verify_node(Path::new(path)).is_err(), "{path}");
        }
    }

    /// A private sysfs/dri tree: renderD128 on PCI 0000:00:02.0 (8086:7d51),
    /// renderD129 on 0000:01:00.0 (1002:73ff), renderD130 on a platform device.
    #[cfg(unix)]
    struct FakeSys {
        root: PathBuf,
    }
    #[cfg(unix)]
    impl FakeSys {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-host-env-sys-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            for dir in ["sys/class/drm", "sys/dev/char", "dri"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let fake = Self { root };
            fake.node(
                128,
                "pci0000:00/0000:00:02.0",
                Some(("0x8086\n", "0x7d51\n")),
            );
            fake.node(
                129,
                "pci0000:00/0000:00:01.0/0000:01:00.0",
                Some(("0x1002\n", "0x73ff\n")),
            );
            fake.node(130, "platform/gpu", None);
            fake
        }
        fn sys(&self) -> PathBuf {
            self.root.join("sys")
        }
        fn dri(&self) -> PathBuf {
            self.root.join("dri")
        }
        fn node(&self, minor: u32, parent: &str, ids: Option<(&str, &str)>) {
            use std::os::unix::fs::symlink;
            let device = self.sys().join("devices").join(parent);
            let node = device.join(format!("drm/renderD{minor}"));
            std::fs::create_dir_all(&node).unwrap();
            if let Some((vendor, id)) = ids {
                std::fs::write(device.join("vendor"), vendor).unwrap();
                std::fs::write(device.join("device"), id).unwrap();
                std::fs::write(device.join("class"), "0x030000\n").unwrap();
            }
            symlink(&node, self.sys().join(format!("class/drm/renderD{minor}"))).unwrap();
            symlink(&node, self.sys().join(format!("dev/char/226:{minor}"))).unwrap();
            std::fs::write(self.dri().join(format!("renderD{minor}")), []).unwrap();
        }
        fn find(
            &self,
            address: Option<&str>,
            vendor: u32,
            device: u32,
        ) -> Result<(PathBuf, NodeMatch), SysError> {
            let gpu = GpuIdentity {
                pci_address: address.map(str::to_owned),
                vendor,
                device,
            };
            match_gpu(&self.sys(), &self.dri(), &gpu)
        }
    }
    #[cfg(unix)]
    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    #[test]
    fn adapter_pci_address_selects_its_render_node() {
        let sys = FakeSys::new("address");
        let dgpu = (sys.dri().join("renderD129"), NodeMatch::PciAddress);
        assert_eq!(
            sys.find(Some("0000:01:00.0"), 0x1002, 0x73ff).unwrap(),
            dgpu
        );
        // Vulkan reports lowercase; an uppercase report still names the same device.
        assert_eq!(
            sys.find(Some("0000:01:00.0".to_uppercase().as_str()), 0x1002, 0x73ff)
                .unwrap(),
            dgpu
        );
        assert_eq!(
            sys.find(Some("0000:00:02.0"), 0x8086, 0x7d51).unwrap(),
            (sys.dri().join("renderD128"), NodeMatch::PciAddress)
        );
        // The address is authoritative, but its ids must agree with sysfs.
        assert!(matches!(
            sys.find(Some("0000:00:02.0"), 0x1002, 0x73ff),
            Err(SysError::Untrusted { .. })
        ));
        assert!(matches!(
            sys.find(Some("0000:02:00.0"), 0x10de, 0x2684),
            Err(SysError::NotFound { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn driver_is_the_name_of_the_device_driver_link() {
        let sys = FakeSys::new("driver");
        let node = Path::new("/dev/dri/renderD129");
        assert!(matches!(
            driver_of(&sys.sys(), node),
            Err(SysError::Io { .. })
        ));
        let device = node_sysfs(&sys.sys(), "renderD129").unwrap().parent;
        std::os::unix::fs::symlink("../../bus/pci/drivers/nvidia", device.join("driver")).unwrap();
        assert_eq!(driver_of(&sys.sys(), node).unwrap(), "nvidia");
    }

    #[cfg(unix)]
    #[test]
    fn without_an_address_only_unique_pci_ids_match() {
        let sys = FakeSys::new("ids");
        assert_eq!(
            sys.find(None, 0x8086, 0x7d51).unwrap(),
            (sys.dri().join("renderD128"), NodeMatch::PciIds)
        );
        assert!(matches!(
            sys.find(None, 0x10de, 0x2684),
            Err(SysError::NotFound { .. })
        ));
        // A second identical GPU makes the ids ambiguous: no guess.
        sys.node(
            131,
            "pci0000:00/0000:00:01.1/0000:02:00.0",
            Some(("0x1002\n", "0x73ff\n")),
        );
        assert!(matches!(
            sys.find(None, 0x1002, 0x73ff),
            Err(SysError::Untrusted { .. })
        ));
        assert_eq!(
            sys.find(Some("0000:02:00.0"), 0x1002, 0x73ff).unwrap(),
            (sys.dri().join("renderD131"), NodeMatch::PciAddress)
        );
    }

    #[cfg(unix)]
    #[test]
    fn sysfs_association_and_ids_fail_closed() {
        let sys = FakeSys::new("closed");
        let platform = node_sysfs(&sys.sys(), "renderD130").unwrap();
        assert_eq!(platform.pci, None, "a platform GPU has no PCI identity");
        let intel = node_sysfs(&sys.sys(), "renderD128").unwrap();
        let device = sys
            .sys()
            .canonicalize()
            .unwrap()
            .join("devices/pci0000:00/0000:00:02.0");
        assert_eq!(intel.parent, device);
        assert_eq!(intel.render, device.join("drm/renderD128"));
        assert_eq!(
            intel.pci,
            Some(PciDevice {
                address: "0000:00:02.0".to_owned(),
                vendor: 0x8086,
                device: 0x7d51,
                class: 0x030000,
            })
        );
        // class/drm and dev/char must name the same device directory.
        std::fs::remove_file(sys.sys().join("dev/char/226:129")).unwrap();
        std::os::unix::fs::symlink(
            sys.sys()
                .join("devices/pci0000:00/0000:00:02.0/drm/renderD128"),
            sys.sys().join("dev/char/226:129"),
        )
        .unwrap();
        assert!(sys.find(Some("0000:00:02.0"), 0x8086, 0x7d51).is_err());
        let sys = FakeSys::new("attr");
        std::fs::write(
            sys.sys().join("devices/pci0000:00/0000:00:02.0/vendor"),
            "8086\n",
        )
        .unwrap();
        assert!(sys.find(Some("0000:01:00.0"), 0x1002, 0x73ff).is_err());
        assert!(is_pci_address("0000:01:00.0"));
        for bad in [
            "0000:01:00.8",
            "0000:1:00.0",
            "0000:01:00.0x",
            "0000:0G:00.0",
            "pci0000:00",
        ] {
            assert!(!is_pci_address(bad), "{bad}");
        }
    }

    /// Rules where the sysfs readers of wlr-host-env and wlr-web diverged; the
    /// merged reader takes the stricter side of each.
    #[cfg(unix)]
    #[test]
    fn non_display_pci_device_is_not_a_gpu() {
        let sys = FakeSys::new("class");
        sys.node(
            131,
            "pci0000:00/0000:00:01.2/0000:03:00.0",
            Some(("0x8086\n", "0x0b25\n")),
        );
        std::fs::write(
            sys.sys()
                .join("devices/pci0000:00/0000:00:01.2/0000:03:00.0/class"),
            "0x120000\n",
        )
        .unwrap();
        assert!(matches!(
            sys.find(None, 0x8086, 0x0b25),
            Err(SysError::NotFound { .. })
        ));
        assert!(matches!(
            sys.find(Some("0000:03:00.0"), 0x8086, 0x0b25),
            Err(SysError::Untrusted { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn pci_ids_have_the_kernel_width() {
        let sys = FakeSys::new("width");
        std::fs::write(
            sys.sys().join("devices/pci0000:00/0000:00:02.0/device"),
            "0x7d5\n",
        )
        .unwrap();
        assert!(sys.find(Some("0000:00:02.0"), 0x8086, 0x7d5).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sysfs_path_must_end_in_the_node_name() {
        use std::os::unix::fs::symlink;
        let sys = FakeSys::new("name");
        let other = sys
            .sys()
            .join("devices/pci0000:00/0000:00:02.0/drm/renderD999");
        std::fs::create_dir_all(&other).unwrap();
        for link in ["class/drm/renderD128", "dev/char/226:128"] {
            std::fs::remove_file(sys.sys().join(link)).unwrap();
            symlink(&other, sys.sys().join(link)).unwrap();
        }
        assert!(sys.find(Some("0000:00:02.0"), 0x8086, 0x7d51).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sysfs_devices_must_not_be_a_link() {
        let sys = FakeSys::new("devlink");
        let moved = sys.root.join("elsewhere");
        std::fs::rename(sys.sys().join("devices"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, sys.sys().join("devices")).unwrap();
        assert!(sys.find(Some("0000:00:02.0"), 0x8086, 0x7d51).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pci_attributes_are_bounded_and_never_follow_links() {
        let sys = FakeSys::new("attrs");
        let device = sys.sys().join("devices/pci0000:00/0000:00:02.0");
        let class = |sys: &FakeSys| node_sysfs(&sys.sys(), "renderD128").map(|n| n.pci.unwrap());
        for code in ["0x030200\n", "0x038000\n"] {
            std::fs::write(device.join("class"), code).unwrap();
            assert!(class(&sys).unwrap().is_display(), "{code:?}");
        }
        std::fs::write(device.join("class"), "0x020000\n").unwrap();
        assert!(!class(&sys).unwrap().is_display());
        for (name, bad) in [
            ("vendor", "0x80861\n"),
            ("vendor", "8086\n"),
            ("device", "0x7d5g\n"),
            ("class", "0x0300\n"),
            ("class", "0x030000"),
        ] {
            let path = device.join(name);
            let original = std::fs::read(&path).unwrap();
            std::fs::write(&path, bad).unwrap();
            assert!(class(&sys).is_err(), "{name}={bad:?}");
            std::fs::write(path, original).unwrap();
        }
        std::fs::write(device.join("vendor"), "x".repeat(34)).unwrap();
        assert!(class(&sys).is_err());
        std::fs::remove_file(device.join("vendor")).unwrap();
        std::os::unix::fs::symlink("device", device.join("vendor")).unwrap();
        assert!(class(&sys).is_err());
    }
}
