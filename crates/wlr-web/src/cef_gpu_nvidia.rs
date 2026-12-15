//! The extra kernel interfaces of NVIDIA's proprietary driver.
//!
//! Its Vulkan ICD (`libGLX_nvidia.so.0`) does not drive the GPU through the DRM
//! render node alone: it opens the control node `/dev/nvidiactl` and the GPU's
//! own node `/dev/nvidia<minor>`, and refuses to initialise unless
//! `/sys/module/nvidia/initstate` reads `live`. Without them the loader cannot
//! even obtain `vkCreateInstance`, so ANGLE sees no `VK_KHR_surface` and the GPU
//! process exits. Mesa drivers (including nouveau) need none of this, so it is
//! projected only when the chosen device is bound to the `nvidia` kernel driver.
use super::unavailable;
use crate::WebError;
use rustix::fs::{Mode, OFlags};
use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The character major the proprietary driver registers (`NV_MAJOR_DEVICE_NUMBER`).
const MAJOR: u32 = 195;
/// The control node's minor (`NV_CONTROL_DEVICE_MINOR`).
const CONTROL_MINOR: u32 = 255;
/// GPU nodes use minors below the control and modeset minors (254, 255).
const MAX_GPU_MINOR: u32 = 253;
const CONTROL: &str = "/dev/nvidiactl";
const INITSTATE: &str = "/sys/module/nvidia/initstate";
const MAX_INFORMATION: u64 = 16 * 1024;

/// Retained `O_PATH` authorities of one GPU under the proprietary driver.
#[derive(Debug)]
pub(super) struct Nvidia {
    control: File,
    gpu: File,
    gpu_minor: u32,
    initstate: File,
}
impl Nvidia {
    /// The driver's nodes for the PCI device `address` whose sysfs directory is
    /// `device`, or `None` when that device is not bound to the `nvidia` driver.
    pub(super) fn open(device: &Path, address: Option<&str>) -> Result<Option<Self>, WebError> {
        if !bound_to_nvidia(device)? {
            return Ok(None);
        }
        let address =
            address.ok_or_else(|| unavailable("nvidia driver bound to a non-PCI device"))?;
        let information = Path::new("/proc/driver/nvidia/gpus")
            .join(address)
            .join("information");
        let gpu_minor = device_minor(&read_bounded(&information)?)
            .ok_or_else(|| unavailable("nvidia GPU information names no valid device minor"))?;
        let control = open_node(Path::new(CONTROL), CONTROL_MINOR)?;
        let gpu = open_node(&gpu_path(gpu_minor), gpu_minor)?;
        let initstate = File::from(
            rustix::fs::open(
                INITSTATE,
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        if !initstate.metadata()?.is_file() {
            return Err(unavailable("nvidia module initstate is not a regular file"));
        }
        Ok(Some(Self {
            control,
            gpu,
            gpu_minor,
            initstate,
        }))
    }

    /// Re-verifies the retained nodes and projects them with the module state.
    pub(super) fn mount(&self, command: &mut Command) -> Result<Vec<File>, WebError> {
        verify_node(&self.control.metadata()?, CONTROL_MINOR)?;
        verify_node(&self.gpu.metadata()?, self.gpu_minor)?;
        let control = crate::cef_session::high_file(self.control.try_clone()?)?;
        let gpu = crate::cef_session::high_file(self.gpu.try_clone()?)?;
        let initstate = crate::cef_session::high_file(self.initstate.try_clone()?)?;
        project(
            command,
            [control.as_raw_fd(), gpu.as_raw_fd(), initstate.as_raw_fd()],
            self.gpu_minor,
        );
        Ok(vec![control, gpu, initstate])
    }
}

/// The bwrap arguments for retained descriptors of the control node, the GPU
/// node and the module's `initstate`, in that order.
pub(super) fn project(command: &mut Command, fds: [i32; 3], gpu_minor: u32) {
    let [control, gpu, initstate] = fds;
    command
        .arg("--dev-bind")
        .arg(format!("/proc/self/fd/{control}"))
        .arg(CONTROL);
    command
        .arg("--dev-bind")
        .arg(format!("/proc/self/fd/{gpu}"))
        .arg(gpu_path(gpu_minor));
    command
        .args(["--dir", "/sys/module/nvidia", "--ro-bind-fd"])
        .arg(initstate.to_string())
        .arg(INITSTATE);
}

fn gpu_path(minor: u32) -> PathBuf {
    PathBuf::from(format!("/dev/nvidia{minor}"))
}

/// Whether the sysfs device directory's `driver` link names the `nvidia` driver.
fn bound_to_nvidia(device: &Path) -> Result<bool, WebError> {
    match std::fs::read_link(device.join("driver")) {
        Ok(target) => Ok(target.file_name() == Some("nvidia".as_ref())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn read_bounded(path: &Path) -> Result<String, WebError> {
    let mut text = String::new();
    File::open(path)?
        .take(MAX_INFORMATION)
        .read_to_string(&mut text)
        .map_err(|_| unavailable("nvidia GPU information unreadable"))?;
    Ok(text)
}

/// The `Device Minor:` of a `/proc/driver/nvidia/gpus/<pci>/information` text.
pub(super) fn device_minor(information: &str) -> Option<u32> {
    let mut minors = information.lines().filter_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Device Minor").then(|| value.trim().parse::<u32>().ok())
    });
    match (minors.next(), minors.next()) {
        (Some(Some(minor)), None) if minor <= MAX_GPU_MINOR => Some(minor),
        _ => None,
    }
}

fn open_node(path: &Path, minor: u32) -> Result<File, WebError> {
    let file = File::from(
        rustix::fs::open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    verify_node(&file.metadata()?, minor)?;
    Ok(file)
}

fn verify_node(metadata: &std::fs::Metadata, minor: u32) -> Result<(), WebError> {
    if !metadata.file_type().is_char_device()
        || rustix::fs::major(metadata.rdev()) != MAJOR
        || rustix::fs::minor(metadata.rdev()) != minor
    {
        return Err(unavailable(
            "nvidia device node character device/rdev mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_minor_reads_the_single_kernel_line() {
        let information = "Model: \t\t NVIDIA GeForce RTX 4070 SUPER\nIRQ:   \t\t 72\n\
            Bus Location: \t 0000:26:00.0\nDevice Minor: \t 0\nGPU Firmware: \t 620.85.02\n";
        assert_eq!(device_minor(information), Some(0));
        assert_eq!(device_minor("Device Minor: 3\n"), Some(3));
        assert_eq!(device_minor("Model: x\n"), None);
        assert_eq!(device_minor("Device Minor: x\n"), None);
        assert_eq!(device_minor("Device Minor: 254\n"), None);
        assert_eq!(device_minor("Device Minor: 1\nDevice Minor: 2\n"), None);
    }

    #[test]
    fn projection_binds_control_gpu_node_and_module_state() {
        let mut command = Command::new("bwrap");
        project(&mut command, [7, 8, 9], 2);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            args,
            [
                "--dev-bind",
                "/proc/self/fd/7",
                "/dev/nvidiactl",
                "--dev-bind",
                "/proc/self/fd/8",
                "/dev/nvidia2",
                "--dir",
                "/sys/module/nvidia",
                "--ro-bind-fd",
                "9",
                "/sys/module/nvidia/initstate",
            ]
        );
    }

    #[test]
    fn only_a_device_bound_to_the_nvidia_driver_qualifies() {
        let root = std::env::temp_dir().join(format!(
            "wlr-gpu-nvidia-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for (name, driver) in [
            ("prop", Some("nvidia")),
            ("mesa", Some("nouveau")),
            ("none", None),
        ] {
            let device = root.join(name);
            std::fs::create_dir_all(&device).unwrap();
            if let Some(driver) = driver {
                std::os::unix::fs::symlink(
                    format!("../../bus/pci/drivers/{driver}"),
                    device.join("driver"),
                )
                .unwrap();
            }
        }
        assert!(bound_to_nvidia(&root.join("prop")).unwrap());
        assert!(!bound_to_nvidia(&root.join("mesa")).unwrap());
        assert!(!bound_to_nvidia(&root.join("none")).unwrap());
        // Not proprietary: no NVIDIA nodes are looked up at all.
        assert!(
            Nvidia::open(&root.join("mesa"), Some("0000:01:00.0"))
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
