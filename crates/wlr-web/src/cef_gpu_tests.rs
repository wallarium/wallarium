use super::*;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{PermissionsExt, symlink};

fn identity() -> NodeIdentity {
    NodeIdentity {
        minor: 128,
        device: 7,
        inode: 9,
        rdev: rustix::fs::makedev(226, 128),
    }
}
fn args(flags: &[&str]) -> Vec<String> {
    flags.iter().map(|s| (*s).into()).collect()
}
#[test]
fn expected_identity_and_entry_coherence_are_bounded_and_fail_closed() {
    let token = identity().encode();
    assert_eq!(NodeIdentity::decode(&token).unwrap(), identity());
    for invalid in [
        "",
        "128:7:9",
        "128:7:9:1:2",
        "0128:7:9:0",
        "128:7:0:0",
        "128:7:9:18446744073709551616",
        "128:7:9:1",
        "１２８:7:9:1",
    ] {
        assert!(NodeIdentity::decode(invalid).is_err(), "{invalid}");
    }
    assert!(NodeIdentity::decode(&"1".repeat(97)).is_err());
    let cpu = args(&CPU_FLAGS);
    let hardware = args(&HARDWARE_FLAGS);
    assert_eq!(validate_entry(&cpu, None, None).unwrap(), None);
    assert!(validate_entry(&hardware, None, None).is_err());
    assert!(validate_entry(&cpu, None, Some(ICD_DEST)).is_err());
    // The software profile may name only the bundled SwiftShader ICD.
    assert_eq!(
        validate_entry(&cpu, None, Some(SOFTWARE_ICD)).unwrap(),
        None
    );
    for driver in [
        "/usr/share/vulkan/icd.d/intel_icd.json",
        "/runtime/vk_swiftshader_icd.json:/wlr-gpu/icd.json",
        "",
    ] {
        assert!(
            validate_entry(&cpu, None, Some(driver)).is_err(),
            "{driver}"
        );
    }
    assert!(validate_entry(&hardware, None, Some(SOFTWARE_ICD)).is_err());
    assert!(validate_entry(&hardware, Some(&token), Some(SOFTWARE_ICD)).is_err());
    assert_eq!(
        validate_entry(&hardware, Some(&token), Some(ICD_DEST)).unwrap(),
        Some(identity())
    );
    for driver in [
        None,
        Some("/usr/share/vulkan/icd.d/unselected.json"),
        Some("file:///etc/passwd"),
    ] {
        assert!(validate_entry(&hardware, Some(&token), driver).is_err());
    }
    assert!(validate_entry(&cpu, Some(&token), Some(ICD_DEST)).is_err());
    for flag in HARDWARE_FLAGS {
        let mut missing = hardware.clone();
        missing.retain(|f| f != flag);
        assert!(validate_entry(&missing, Some(&token), Some(ICD_DEST)).is_err());
        let mut duplicate = hardware.clone();
        duplicate.push(flag.into());
        assert!(validate_entry(&duplicate, Some(&token), Some(ICD_DEST)).is_err());
    }
    for flag in [
        "--no-sandbox",
        "--disable-gpu-sandbox",
        "--ignore-gpu-blocklist",
        "--enable-unsafe-swiftshader",
        "--in-process-gpu",
        "--use-angle=swiftshader",
        "--disable-gpu",
    ] {
        let mut bad = hardware.clone();
        bad.push(flag.into());
        assert!(
            validate_entry(&bad, Some(&token), Some(ICD_DEST)).is_err(),
            "{flag}"
        );
    }
    // Chromium filters its generated subprocess switches, but inherited exact
    // expected metadata/privateICD remains required if hardware flags are present.
    assert_eq!(
        validate_entry(&args(&["--type=renderer"]), Some(&token), Some(ICD_DEST)).unwrap(),
        Some(identity())
    );
}
/// Decision `web/shm-frames-gpu-compositing`: the shared-memory hardware profile
/// keeps ANGLE/Vulkan for WebGL and composites on the GPU, so Canvas 2D is not
/// rasterized in software on the renderer main thread.
#[test]
fn hardware_profile_keeps_gpu_webgl_and_composites_on_gpu() {
    let hardware = args(&HARDWARE_FLAGS);
    for required in [
        "--use-gl=angle",
        "--use-angle=vulkan",
        "--disable-software-rasterizer",
    ] {
        assert!(hardware.iter().any(|a| a == required), "{required}");
    }
    for forbidden in ["--disable-gpu-compositing", "--disable-gpu"] {
        assert!(!hardware.iter().any(|a| a == forbidden), "{forbidden}");
    }
    let token = identity().encode();
    assert_eq!(
        validate_entry(&hardware, Some(&token), Some(ICD_DEST)).unwrap(),
        Some(identity())
    );
    // Software compositing belongs to the CPU profile only.
    let mut software_composited = hardware.clone();
    software_composited.push("--disable-gpu-compositing".into());
    assert!(validate_entry(&software_composited, Some(&token), Some(ICD_DEST)).is_err());
}
/// ELF identification bytes for this host (or the other pointer width).
pub(super) fn elf(native: bool) -> Vec<u8> {
    let class = match (cfg!(target_pointer_width = "64"), native) {
        (true, true) | (false, false) => 2,
        _ => 1,
    };
    let data = if cfg!(target_endian = "little") { 1 } else { 2 };
    let machine: u16 = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        "x86" => 3,
        "arm" => 40,
        "riscv64" => 243,
        "powerpc64" => 21,
        _ => 0,
    };
    let mut header = vec![0; 64];
    header[..4].copy_from_slice(b"\x7fELF");
    header[4] = class;
    header[5] = data;
    header[6] = 1;
    let machine = if data == 1 {
        machine.to_le_bytes()
    } else {
        machine.to_be_bytes()
    };
    header[18..20].copy_from_slice(&machine);
    header
}
struct Fixture {
    root: PathBuf,
    catalog: PathBuf,
    libraries: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-gpu-policy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let catalog = root.join("icd");
        let libraries = root.join("lib");
        std::fs::create_dir(&catalog).unwrap();
        std::fs::create_dir(&libraries).unwrap();
        std::fs::write(libraries.join("libtest.so"), elf(true)).unwrap();
        let fixture = Self {
            root,
            catalog,
            libraries,
        };
        fixture.write("valid.json", "libtest.so");
        fixture
    }
    fn layout(&self) -> Layout {
        Layout {
            catalogs: vec![self.catalog.clone()],
            libraries: vec![self.libraries.clone()],
            visible: self.root.clone(),
            owner: std::fs::metadata(&self.root).unwrap().uid(),
        }
    }
    fn write(&self, name: &str, library: &str) {
        self.write_in(&self.catalog, name, library);
    }
    fn write_in(&self, catalog: &Path, name: &str, library: &str) {
        std::fs::write(catalog.join(name),serde_json::to_vec(&serde_json::json!({"file_format_version":"1.0.1","ICD":{"api_version":"1.4.354","library_path":library}})).unwrap()).unwrap();
    }
    fn open(&self, name: &str) -> Result<File, WebError> {
        open_icd(&self.layout(), &self.catalog, Path::new(name), None).map(|(file, _)| file)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
#[test]
fn private_icd_uses_verified_absolute_library_and_sealed_retention_without_loading() {
    let fixture = Fixture::new();
    let original_catalog = std::fs::read(fixture.catalog.join("valid.json")).unwrap();
    let runtime = fixture.root.join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::write(
        runtime.join("libtest.so"),
        b"conflicting same-basename runtime driver; never loaded",
    )
    .unwrap();
    let mut file = fixture.open("valid.json").unwrap();
    assert_eq!(
        std::fs::read(fixture.catalog.join("valid.json")).unwrap(),
        original_catalog,
        "catalog is not rewritten"
    );
    let original = file.metadata().unwrap();
    let recovery = file.try_clone().unwrap(); // Real retained FD ownership across launch/recovery.
    let seals = rustix::fs::fcntl_get_seals(&file).unwrap();
    assert!(seals.contains(
        rustix::fs::SealFlags::WRITE
            | rustix::fs::SealFlags::GROW
            | rustix::fs::SealFlags::SHRINK
            | rustix::fs::SealFlags::SEAL
    ));
    assert!(file.write_all(b"mutate").is_err());
    assert!(file.set_len(original.len() + 1).is_err());
    assert!(file.set_len(0).is_err());
    assert!(
        rustix::io::fcntl_getfd(&file)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    std::fs::rename(
        fixture.catalog.join("valid.json"),
        fixture.catalog.join("old.json"),
    )
    .unwrap();
    std::fs::write(
        fixture.catalog.join("valid.json"),
        b"replacement must not be adopted",
    )
    .unwrap();
    assert_eq!(
        (
            file.metadata().unwrap().dev(),
            file.metadata().unwrap().ino()
        ),
        (original.dev(), original.ino())
    );
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut bytes = String::new();
    file.read_to_string(&mut bytes).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&bytes).unwrap()["ICD"]["library_path"],
        fixture
            .libraries
            .join("libtest.so")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    let value: serde_json::Value = serde_json::from_str(&bytes).unwrap();
    assert_ne!(
        value["ICD"]["library_path"],
        runtime.join("libtest.so").to_str().unwrap()
    );
    drop(file);
    assert_eq!(
        (
            recovery.metadata().unwrap().dev(),
            recovery.metadata().unwrap().ino()
        ),
        (original.dev(), original.ino())
    );
    assert!(
        rustix::fs::fcntl_get_seals(&recovery)
            .unwrap()
            .contains(seals)
    );
}
#[test]
fn actual_icd_files_reject_symlink_size_missing_nonregular_and_library_escape() {
    let fixture = Fixture::new();
    symlink("valid.json", fixture.catalog.join("link.json")).unwrap();
    File::create(fixture.catalog.join("big.json"))
        .unwrap()
        .set_len(MAX_ICD + 1)
        .unwrap();
    std::fs::create_dir(fixture.catalog.join("directory.json")).unwrap();
    std::fs::write(fixture.catalog.join("invalid.json"), b"{truncated").unwrap();
    fixture.write("escape.json", "../outside.so");
    fixture.write("missing-library.json", "missing.so");
    std::fs::write(fixture.root.join("outside.so"), b"not admitted").unwrap();
    symlink(
        fixture.root.join("outside.so"),
        fixture.libraries.join("escape.so"),
    )
    .unwrap();
    fixture.write("linked-library.json", "escape.so");
    fixture.write("writable.json", "libtest.so");
    std::fs::set_permissions(
        fixture.catalog.join("writable.json"),
        std::fs::Permissions::from_mode(0o666),
    )
    .unwrap();
    for name in [
        "link.json",
        "big.json",
        "missing.json",
        "directory.json",
        "invalid.json",
        "escape.json",
        "missing-library.json",
        "linked-library.json",
        "writable.json",
        "../valid.json",
        "/valid.json",
    ] {
        assert!(fixture.open(name).is_err(), "{name}");
    }
}
#[test]
fn actual_regular_symlink_and_foreign_character_metadata_cannot_be_render_authority() {
    let fixture = Fixture::new();
    let regular = std::fs::symlink_metadata(fixture.libraries.join("libtest.so")).unwrap();
    assert!(NodeIdentity::from_metadata(&regular, "renderD128").is_err());
    let foreign = std::fs::symlink_metadata("/dev/null").unwrap();
    assert!(
        NodeIdentity::from_metadata(&foreign, "renderD128").is_err(),
        "foreigncharacter rdev1:3 is notDRM226:128"
    );
    assert!(identity().verify(&foreign).is_err());
    symlink("libtest.so", fixture.libraries.join("link")).unwrap();
    let link = std::fs::symlink_metadata(fixture.libraries.join("link")).unwrap();
    assert!(identity().verify(&link).is_err());
    for name in [
        "card1",
        "controlD64",
        "renderD0128",
        "renderD127",
        "renderD4294967296",
        "../renderD128",
    ] {
        assert!(NodeIdentity::from_metadata(&foreign, name).is_err());
    }
    for path in [
        "/dev/null",
        "/dev/dri/../null",
        "/tmp/renderD128",
        "renderD128",
    ] {
        assert!(Hardware::open(Path::new(path), Path::new("/missing.json")).is_err());
    }
    // No DRM device is opened here, and a synthetic metadata token is never a
    // successful mounted-device or GPU proof. That requires a native run.
}

fn intel() -> PciId {
    PciId {
        vendor: 0x8086,
        device: 0x7d51,
    }
}
#[test]
fn selection_takes_the_first_node_whose_vendor_has_a_trusted_icd() {
    let fixture = Fixture::new();
    std::fs::write(fixture.libraries.join("libvulkan_intel.so"), elf(true)).unwrap();
    fixture.write("intel_icd.json", "libvulkan_intel.so");
    let layout = fixture.layout();
    let nodes = [
        PathBuf::from("/dev/dri/renderD128"),
        PathBuf::from("/dev/dri/renderD129"),
    ];
    let amd = PciId {
        vendor: 0x1002,
        device: 0x744c,
    };
    // An AMD node without a radeon ICD is refused; the Intel one qualifies.
    let mut inspected = Vec::new();
    let choice = choose(
        &nodes,
        |node| {
            inspected.push(node.to_owned());
            Ok(if node.ends_with("renderD128") {
                amd
            } else {
                intel()
            })
        },
        &layout,
        &GpuSelection::default(),
    )
    .unwrap();
    assert_eq!(inspected, nodes);
    assert_eq!(choice.render, nodes[1]);
    assert_eq!(choice.icd, fixture.catalog.join("intel_icd.json"));
    assert_eq!(choice.pci, intel());
    // Order, not directory listing, decides: the first qualifying minor wins.
    let choice = choose(&nodes, |_| Ok(intel()), &layout, &GpuSelection::default()).unwrap();
    assert_eq!(choice.render, nodes[0]);
    // Every refusal is named.
    let error = choose(
        &nodes,
        |node| {
            if node.ends_with("renderD128") {
                Ok(amd)
            } else {
                Ok(PciId {
                    vendor: 0x1234,
                    device: 1,
                })
            }
        },
        &layout,
        &GpuSelection::default(),
    )
    .unwrap_err();
    let WebError::IsolationUnavailable(message) = error else {
        panic!("unexpected error kind");
    };
    assert!(
        message.contains(
            "renderD128: no trusted system Vulkan ICD for libvulkan_radeon.so or amdvlk64.so"
        ),
        "{message}"
    );
    assert!(
        message.contains("renderD129: no known Vulkan driver for PCI vendor 1234"),
        "{message}"
    );
    assert!(choose(&[], |_| Ok(intel()), &layout, &GpuSelection::default()).is_err());
    assert!(
        choose(
            &nodes,
            |_| Err(unavailable("unsupported test device")),
            &layout,
            &GpuSelection::default()
        )
        .is_err()
    );
}
#[test]
fn optional_allow_and_deny_lists_narrow_but_never_replace_discovery() {
    let fixture = Fixture::new();
    std::fs::write(fixture.libraries.join("libvulkan_intel.so"), elf(true)).unwrap();
    fixture.write("intel_icd.json", "libvulkan_intel.so");
    let layout = fixture.layout();
    let nodes = [PathBuf::from("/dev/dri/renderD128")];
    let selection = |allow: &str, deny: &str| GpuSelection {
        node: None,
        preferred: None,
        allow: if allow.is_empty() {
            Vec::new()
        } else {
            PciMatch::parse_list(allow).unwrap()
        },
        deny: if deny.is_empty() {
            Vec::new()
        } else {
            PciMatch::parse_list(deny).unwrap()
        },
    };
    for (allow, deny, admitted) in [
        ("", "", true),
        ("8086:*", "", true),
        ("8086:7d51", "", true),
        ("1002:*", "", false),
        ("", "8086:7d51", false),
        ("8086:*", "8086:7d51", false),
        ("", "8086:7d52, 1002:*", true),
    ] {
        assert_eq!(
            choose(&nodes, |_| Ok(intel()), &layout, &selection(allow, deny)).is_ok(),
            admitted,
            "allow={allow} deny={deny}"
        );
    }
    for bad in [
        "",
        "8086",
        "8086:",
        "808:7d51",
        "0x8086:*",
        "8086:7d5g",
        "8086:*:1",
    ] {
        assert!(PciMatch::parse_list(bad).is_err(), "{bad:?}");
    }
    assert!(PciMatch::parse_list(&vec!["8086:*"; 33].join(",")).is_err());
}
#[test]
fn render_adapter_node_is_tried_first_but_never_bypasses_the_lists() {
    let node = |minor: u32| PathBuf::from(format!("/dev/dri/renderD{minor}"));
    let discovered = vec![node(128), node(129), node(130)];
    let default = GpuSelection::default();
    assert_eq!(default.order(discovered.clone()), discovered);
    let preferred = GpuSelection::default().prefer_render_node(node(129));
    assert_eq!(
        preferred.order(discovered.clone()),
        [node(129), node(128), node(130)]
    );
    // A preferred node that discovery no longer lists adds nothing.
    let gone = GpuSelection::default().prefer_render_node(node(131));
    assert_eq!(gone.order(discovered.clone()), discovered);
    // The deny list still refuses the preferred GPU; the next node is chosen.
    let fixture = Fixture::new();
    std::fs::write(fixture.libraries.join("libvulkan_intel.so"), elf(true)).unwrap();
    fixture.write("intel_icd.json", "libvulkan_intel.so");
    let layout = fixture.layout();
    let mut denied = GpuSelection::default().prefer_render_node(node(129));
    denied.deny = PciMatch::parse_list("8086:7d52").unwrap();
    let pci = |path: &Path| {
        Ok(PciId {
            vendor: 0x8086,
            device: if path == node(129) { 0x7d52 } else { 0x7d51 },
        })
    };
    let choice = choose(&denied.order(discovered), pci, &layout, &denied).unwrap();
    assert_eq!(choice.render, node(128));
}
#[test]
fn hardware_loader_sees_only_the_private_icd_without_host_layers() {
    let mut command = Command::new("bwrap");
    hardware_environment(&mut command, identity());
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        args,
        [
            "--setenv",
            "VK_DRIVER_FILES",
            "/wlr-gpu/icd.json",
            "--setenv",
            "VK_LOADER_LAYERS_DISABLE",
            "~implicit~",
            "--setenv",
            "WLR_CEF_GPU_NODE",
            identity().encode().as_str(),
        ]
    );
}
#[test]
fn icd_discovery_prefers_vendor_driver_order_then_catalog_then_name() {
    let fixture = Fixture::new();
    let layout_with = |catalogs: Vec<PathBuf>| Layout {
        catalogs,
        ..fixture.layout()
    };
    std::fs::write(fixture.libraries.join("libvulkan_intel.so"), elf(true)).unwrap();
    std::fs::write(
        fixture.libraries.join("libvulkan_intel_hasvk.so"),
        elf(true),
    )
    .unwrap();
    // Sorted by name hasvk comes first; driver preference still picks ANV.
    fixture.write("intel_hasvk_icd.json", "libvulkan_intel_hasvk.so");
    fixture.write("intel_icd.json", "libvulkan_intel.so");
    let drivers = vendor_drivers(0x8086).unwrap();
    assert_eq!(
        find_icd(&fixture.layout(), drivers).unwrap(),
        fixture.catalog.join("intel_icd.json")
    );
    std::fs::remove_file(fixture.catalog.join("intel_icd.json")).unwrap();
    assert_eq!(
        find_icd(&fixture.layout(), drivers).unwrap(),
        fixture.catalog.join("intel_hasvk_icd.json")
    );
    // An earlier (administrator) catalog wins for the same driver.
    let etc = fixture.root.join("etc-icd");
    std::fs::create_dir(&etc).unwrap();
    fixture.write_in(&etc, "zz_intel.json", "libvulkan_intel.so");
    fixture.write("intel_icd.json", "libvulkan_intel.so");
    assert_eq!(
        find_icd(
            &layout_with(vec![etc.clone(), fixture.catalog.clone()]),
            drivers
        )
        .unwrap(),
        etc.join("zz_intel.json")
    );
    // An untrusted catalog is skipped, never read.
    std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        find_icd(
            &layout_with(vec![etc.clone(), fixture.catalog.clone()]),
            drivers
        )
        .unwrap(),
        fixture.catalog.join("intel_icd.json")
    );
    std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Missing catalogs are skipped; no matching driver is an explicit refusal.
    assert!(find_icd(&layout_with(vec![fixture.root.join("absent")]), drivers).is_err());
    assert!(find_icd(&fixture.layout(), vendor_drivers(0x1002).unwrap()).is_err());
}
#[test]
fn multilib_manifests_choose_the_driver_built_for_this_architecture() {
    let fixture = Fixture::new();
    let lib32 = fixture.root.join("lib32");
    let lib64 = fixture.root.join("lib64");
    std::fs::create_dir(&lib32).unwrap();
    std::fs::create_dir(&lib64).unwrap();
    std::fs::write(lib32.join("libvulkan_radeon.so"), elf(false)).unwrap();
    std::fs::write(lib64.join("libvulkan_radeon.so"), elf(true)).unwrap();
    // Fedora-style absolute manifests: the foreign one sorts first.
    fixture.write(
        "radeon_icd.i686.json",
        lib32.join("libvulkan_radeon.so").to_str().unwrap(),
    );
    fixture.write(
        "radeon_icd.x86_64.json",
        lib64.join("libvulkan_radeon.so").to_str().unwrap(),
    );
    let drivers = vendor_drivers(0x1002).unwrap();
    assert_eq!(
        find_icd(&fixture.layout(), drivers).unwrap(),
        fixture.catalog.join("radeon_icd.x86_64.json")
    );
    assert!(
        open_icd(
            &fixture.layout(),
            &fixture.catalog,
            Path::new("radeon_icd.i686.json"),
            Some(drivers)
        )
        .is_err()
    );
    let (_, driver) = open_icd(
        &fixture.layout(),
        &fixture.catalog,
        Path::new("radeon_icd.x86_64.json"),
        Some(drivers),
    )
    .unwrap();
    assert_eq!(
        driver,
        lib64.join("libvulkan_radeon.so").canonicalize().unwrap()
    );
    // Basename search follows directory order and skips the foreign copy.
    let layout = Layout {
        libraries: vec![lib32.clone(), lib64.clone()],
        ..fixture.layout()
    };
    assert_eq!(
        find_library(&layout, "libvulkan_radeon.so")
            .unwrap()
            .unwrap()
            .path,
        lib64.join("libvulkan_radeon.so").canonicalize().unwrap()
    );
    // A non-ELF library is refused, not skipped; outside the visible tree is refused.
    std::fs::write(lib64.join("libvulkan_radeon.so"), b"not an object").unwrap();
    assert!(find_library(&layout, "libvulkan_radeon.so").is_err());
    let invisible = Layout {
        visible: lib32.clone(),
        ..fixture.layout()
    };
    assert!(driver_library(&invisible, lib64.join("x.so").to_str().unwrap()).is_err());
    for bad in ["relative/libx.so", "/usr/lib/../lib/libx.so", "/usr/lib/"] {
        assert!(driver_library(&fixture.layout(), bad).is_err(), "{bad}");
    }
}
#[test]
fn display_pci_requires_a_pci_display_controller() {
    use wlr_host_env::drm::{NodeSysfs, PciDevice};
    let node = |class| NodeSysfs {
        render: PathBuf::from("/sys/devices/pci0000:00/0000:00:02.0/drm/renderD128"),
        parent: PathBuf::from("/sys/devices/pci0000:00/0000:00:02.0"),
        pci: Some(PciDevice {
            address: "0000:00:02.0".to_owned(),
            vendor: 0x8086,
            device: 0x7d51,
            class,
        }),
    };
    // Any display subclass: VGA, 3D controller (hybrid laptops), other display.
    for class in [0x03_0000, 0x03_0200, 0x03_8000] {
        assert_eq!(display_pci(&node(class)).unwrap(), intel());
    }
    assert!(display_pci(&node(0x02_0000)).is_err());
    let platform = NodeSysfs {
        pci: None,
        ..node(0x03_0000)
    };
    assert!(display_pci(&platform).is_err());
}
#[test]
fn icd_driver_must_match_the_expected_vendor_drivers() {
    let fixture = Fixture::new();
    let layout = fixture.layout();
    assert!(
        open_icd(
            &layout,
            &fixture.catalog,
            Path::new("valid.json"),
            Some(&["libvulkan_intel.so"])
        )
        .is_err()
    );
    assert!(
        open_icd(
            &layout,
            &fixture.catalog,
            Path::new("valid.json"),
            Some(&["libtest.so"])
        )
        .is_ok()
    );
}
#[test]
fn production_config_handoff_reopens_independent_zero_offset_for_every_launch() {
    let fixture = Fixture::new();
    let mut retained = fixture.open("valid.json").unwrap();
    let mut expected = Vec::new();
    retained.read_to_end(&mut expected).unwrap();
    assert!(!expected.is_empty());
    let retained_at_end = retained.stream_position().unwrap();
    let mut first = config_handoff(&retained).unwrap();
    let mut second = config_handoff(&retained).unwrap();
    assert_eq!(first.stream_position().unwrap(), 0);
    assert_eq!(second.stream_position().unwrap(), 0);
    let mut prefix = [0; 7];
    first.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, &expected[..7]);
    assert_eq!(second.stream_position().unwrap(), 0);
    assert_eq!(retained.stream_position().unwrap(), retained_at_end);
    let mut second_bytes = Vec::new();
    second.read_to_end(&mut second_bytes).unwrap();
    assert_eq!(second_bytes, expected);
    let mut rest = Vec::new();
    first.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, expected[7..]);
    let mut recovery = config_handoff(&retained).unwrap();
    drop(retained);
    assert_eq!(recovery.stream_position().unwrap(), 0);
    let mut recovered = Vec::new();
    recovery.read_to_end(&mut recovered).unwrap();
    assert_eq!(recovered, expected);
    assert!(recovery.write_all(b"mutation").is_err());
    assert!(
        rustix::io::fcntl_getfd(&recovery)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    assert!(rustix::fs::fcntl_get_seals(&recovery).unwrap().contains(
        rustix::fs::SealFlags::WRITE
            | rustix::fs::SealFlags::GROW
            | rustix::fs::SealFlags::SHRINK
            | rustix::fs::SealFlags::SEAL
    ));
}

#[test]
fn accelerated_browser_entry_requires_exact_wayland_profile_and_path_switch() {
    let path = crate::cef_gpu_frames::PATH_ARG;
    let token = identity().encode();
    let validate = |argv: Vec<String>| validate_entry(&argv, Some(&token), Some(ICD_DEST));
    let mut accelerated = args(&ACCELERATED_FLAGS);
    assert!(validate(accelerated.clone()).is_err(), "missing path");
    accelerated.push(path.into());
    assert_eq!(validate(accelerated.clone()).unwrap(), Some(identity()));
    let mut gl = args(&ACCELERATED_GL_FLAGS);
    assert!(validate(gl.clone()).is_err(), "GL without the DMA-BUF path");
    gl.push(path.into());
    assert_eq!(validate(gl.clone()).unwrap(), Some(identity()));
    assert_eq!(Angle::of_launch(&gl), Some(Angle::Gl));
    assert_eq!(Angle::of_launch(&accelerated), Some(Angle::Vulkan));
    assert_eq!(Angle::of_launch(&args(&HARDWARE_FLAGS)), None);
    gl.push("--use-angle=vulkan".into());
    assert!(validate(gl).is_err(), "two ANGLE backends");
    for flag in [
        "--use-angle=gl-egl",
        "--disable-gpu-compositing",
        "--ozone-platform=headless",
        "--disable-gpu",
        "--use-gl=egl",
        "--use-angle=swiftshader",
        "--ozone-platform=wayland",
        "--wlr-frame-path=cpu",
        path,
    ] {
        let mut mixed = accelerated.clone();
        mixed.push(flag.into());
        assert!(validate(mixed).is_err(), "{flag}");
    }
    let mut cpu = args(&HARDWARE_FLAGS);
    cpu.push(path.into());
    assert!(validate(cpu).is_err());
    assert!(validate_entry(&accelerated, None, Some(SOFTWARE_ICD)).is_err());
    assert!(validate(vec!["--type=gpu-process".into(), path.into()]).is_ok());
}

#[test]
fn browser_profile_selects_flags_scope_and_frames() {
    use crate::cef_scope_limits::ViewCount;
    use crate::sandbox::ScopeProfile;
    for (dmabuf_frames, hardware, profile, flags, scope, memory_max, arg, frames) in [
        (
            None,
            false,
            BrowserProfile::Cpu,
            CPU_FLAGS.as_slice(),
            ScopeProfile::SoftwareComposited,
            1024 * 1024 * 1024,
            "--wlr-scope-profile=software",
            "shared-memory",
        ),
        (
            None,
            true,
            BrowserProfile::GpuSharedMemory,
            HARDWARE_FLAGS.as_slice(),
            ScopeProfile::GpuComposited,
            1792 * 1024 * 1024,
            "--wlr-scope-profile=gpu",
            "shared-memory",
        ),
        (
            Some(Angle::Vulkan),
            false,
            BrowserProfile::GpuDmabuf(Angle::Vulkan),
            ACCELERATED_FLAGS.as_slice(),
            ScopeProfile::GpuComposited,
            1792 * 1024 * 1024,
            "--wlr-scope-profile=gpu",
            "dmabuf",
        ),
        (
            Some(Angle::Vulkan),
            true,
            BrowserProfile::GpuDmabuf(Angle::Vulkan),
            ACCELERATED_FLAGS.as_slice(),
            ScopeProfile::GpuComposited,
            1792 * 1024 * 1024,
            "--wlr-scope-profile=gpu",
            "dmabuf",
        ),
        (
            Some(Angle::Gl),
            true,
            BrowserProfile::GpuDmabuf(Angle::Gl),
            ACCELERATED_GL_FLAGS.as_slice(),
            ScopeProfile::GpuComposited,
            1792 * 1024 * 1024,
            "--wlr-scope-profile=gpu",
            "dmabuf",
        ),
    ] {
        let selected = BrowserProfile::select(dmabuf_frames, hardware);
        let case = format!("dmabuf_frames={dmabuf_frames:?} hardware={hardware}");
        assert_eq!(selected, profile, "{case}");
        assert_eq!(selected.flags(), flags, "{case}");
        assert_eq!(selected.scope(), scope, "{case}");
        assert_eq!(
            selected.scope().limits(ViewCount::ONE).memory_max,
            memory_max,
            "{case}"
        );
        assert_eq!(selected.scope().bootstrap_arg(), arg, "{case}");
        assert_eq!(ScopeProfile::from_bootstrap_arg(arg), Some(scope), "{case}");
        assert_eq!(selected.frames_label(), frames, "{case}");
    }
}

#[test]
fn the_gpu_is_listed_on_the_sandbox_pci_bus_by_a_link_to_its_bound_directory() {
    let device = Path::new("/sys/devices/pci0000:20/0000:20:03.1/0000:26:00.0");
    let mut command = Command::new("bwrap");
    list_on_pci_bus(&mut command, device, "0000:26:00.0");
    let args: Vec<_> = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    assert_eq!(
        args,
        [
            "--dir",
            "/sys/bus/pci/devices",
            "--symlink",
            "/sys/devices/pci0000:20/0000:20:03.1/0000:26:00.0",
            "/sys/bus/pci/devices/0000:26:00.0",
        ]
    );
}

#[test]
fn angle_uses_gl_only_on_nvidia_with_its_egl_installed() {
    let fixture = Fixture::new();
    let egl = fixture.libraries.join("libEGL.so.1");
    let vendor = fixture.libraries.join("libEGL_nvidia.so.0");
    let choose = |nvidia| nvidia_egl(&fixture.layout(), nvidia);
    assert_eq!(choose(true), None, "no EGL");
    std::fs::write(&egl, elf(true)).unwrap();
    assert_eq!(choose(true), None, "no EGL of the driver");
    std::fs::write(&vendor, elf(true)).unwrap();
    assert_eq!(choose(true), Some(vendor.canonicalize().unwrap()));
    assert_eq!(choose(false), None, "another driver");
    std::fs::write(&vendor, b"not an object").unwrap();
    assert_eq!(choose(true), None, "an unusable library");
}

/// Debian links the library through `/etc/alternatives`, which the sandbox lacks.
#[test]
fn the_egl_vendor_names_the_library_behind_alternatives() {
    let fixture = Fixture::new();
    std::fs::write(fixture.libraries.join("libEGL.so.1"), elf(true)).unwrap();
    let current = fixture.libraries.join("nvidia/current");
    std::fs::create_dir_all(&current).unwrap();
    let library = current.join("libEGL_nvidia.so.550.163.01");
    std::fs::write(&library, elf(true)).unwrap();
    let alternatives = fixture.root.join("etc/alternatives");
    std::fs::create_dir_all(&alternatives).unwrap();
    let alternative = alternatives.join("glx--libEGL_nvidia.so.0");
    symlink(&library, &alternative).unwrap();
    symlink(&alternative, fixture.libraries.join("libEGL_nvidia.so.0")).unwrap();
    assert_eq!(
        nvidia_egl(&fixture.layout(), true),
        Some(library.canonicalize().unwrap())
    );
}

#[test]
fn only_the_zygote_of_the_gpu_process_changes_its_heap() {
    assert!(forks_gpu_process(&args(&[
        "--type=zygote",
        "--no-zygote-sandbox"
    ])));
    assert!(!forks_gpu_process(&args(&["--type=zygote"])));
    assert!(!forks_gpu_process(&args(&["--no-zygote-sandbox"])));
}
