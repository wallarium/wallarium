use super::*;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    runtime: PathBuf,
    libraries: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-cef-projection-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let runtime = root.join("runtime");
        let libraries = root.join("lib");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::create_dir(&libraries).unwrap();
        for name in FILES {
            std::fs::write(runtime.join(name), name.as_bytes()).unwrap();
        }
        std::fs::create_dir(runtime.join("locales")).unwrap();
        std::fs::write(runtime.join("locales/en-US.pak"), b"trusted fixture locale").unwrap();
        std::fs::write(
            libraries.join("libvulkan.so.1.0"),
            super::super::tests::elf(true),
        )
        .unwrap();
        symlink("libvulkan.so.1.0", libraries.join("libvulkan.so.1")).unwrap();
        Self {
            root,
            runtime,
            libraries,
        }
    }
    fn layout(&self) -> Layout {
        Layout {
            catalogs: Vec::new(),
            libraries: vec![self.libraries.clone()],
            visible: self.root.clone(),
            owner: std::fs::metadata(&self.root).unwrap().uid(),
        }
    }
    fn project(&self) -> Result<(Command, Vec<File>), WebError> {
        let loader = open_system_loader(&self.layout())?.file;
        let mut command = Command::new("/usr/bin/bwrap");
        let files = mount(&mut command, &self.runtime, &loader)?;
        Ok((command, files))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn actual_projection_keeps_fixed_readonly_fd_identities_and_adjacent_loader() {
    let fixture = Fixture::new();
    std::fs::write(
        fixture.runtime.join("libvulkan.so.1"),
        b"conflicting runtime loader must not be admitted",
    )
    .unwrap();
    std::fs::write(fixture.runtime.join("arbitrary-extra"), b"not projected").unwrap();
    std::fs::write(
        fixture.runtime.join("chrome-sandbox"),
        b"trusted optional file",
    )
    .unwrap();
    let (command, files) = fixture.project().unwrap();
    assert_eq!(files.len(), 13);
    let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
    assert_eq!(&args[..2], ["--dir", "/runtime"]);
    assert_eq!(
        &args[args.len() - 3..],
        ["--symlink", "libvulkan.so.1", "/runtime/libvulkan.so"]
    );
    assert!(!args.iter().any(|arg| {
        [
            "--bind",
            "--dev-bind",
            "--tmpfs",
            "--overlay",
            "--setenv",
            "--remount-ro",
        ]
        .contains(arg)
    }));
    assert!(!args.iter().any(|arg| arg.contains("arbitrary-extra")));
    let mut mounts = 0;
    for entry in args.windows(3).filter(|a| a[0] == "--ro-bind-fd") {
        let fd: i32 = entry[1].parse().unwrap();
        let file = files
            .iter()
            .find(|f| f.as_raw_fd() == fd)
            .expect("mount owns its exact FD");
        assert!(
            rustix::io::fcntl_getfd(file)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        let name = entry[2].strip_prefix("/runtime/").unwrap();
        let expected = if name == "libvulkan.so.1" {
            fixture.libraries.join(name)
        } else {
            fixture.runtime.join(name)
        };
        let metadata = expected.metadata().unwrap();
        let actual = file.metadata().unwrap();
        assert_eq!(
            (actual.dev(), actual.ino()),
            (metadata.dev(), metadata.ino())
        );
        if name != "locales" {
            assert!(file.try_clone().unwrap().write_all(b"no mutation").is_err());
        }
        mounts += 1;
    }
    assert_eq!(mounts, files.len());
    let source = fixture.libraries.join("libvulkan.so.1.0");
    let before = source.metadata().unwrap();
    std::fs::rename(&source, fixture.libraries.join("retained-old.so")).unwrap();
    std::fs::write(&source, b"trusted installation replacement").unwrap();
    let retained = files
        .iter()
        .find(|f| f.metadata().unwrap().ino() == before.ino())
        .unwrap();
    assert_eq!(retained.metadata().unwrap().len(), before.len());
    // This proves retained mount arguments/OFD authority, not successful bwrap
    // mounts after a trusted installation change. A live run pins the real files.
}

#[test]
fn actual_projection_refuses_missing_symlink_nonregular_oversize_and_bad_locales() {
    let fixture = Fixture::new();
    let name = FILES[0];
    let path = fixture.runtime.join(name);
    std::fs::remove_file(&path).unwrap();
    assert!(fixture.project().is_err());
    symlink(FILES[1], &path).unwrap();
    assert!(fixture.project().is_err());
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(fixture.project().is_err());
    std::fs::remove_dir(&path).unwrap();
    File::create(&path).unwrap().set_len(MAX_FILE + 1).unwrap();
    assert!(
        matches!(fixture.project(), Err(WebError::IsolationUnavailable(reason)) if reason == "hardware WebGL: projected CEF resource must be a regular file <=512MiB")
    );
    std::fs::write(&path, b"restored").unwrap();
    std::fs::rename(
        fixture.runtime.join("locales"),
        fixture.runtime.join("real-locales"),
    )
    .unwrap();
    symlink("real-locales", fixture.runtime.join("locales")).unwrap();
    assert!(fixture.project().is_err());
    std::fs::remove_file(fixture.runtime.join("locales")).unwrap();
    std::fs::rename(
        fixture.runtime.join("real-locales"),
        fixture.runtime.join("locales"),
    )
    .unwrap();
    assert_eq!(
        fixture.project().unwrap().1.len(),
        12,
        "optional sandbox missing stays optional"
    );
    symlink(FILES[1], fixture.runtime.join("chrome-sandbox")).unwrap();
    assert!(fixture.project().is_err());
}

#[test]
fn actual_system_loader_open_refuses_escape_missing_writable_nonregular_and_size() {
    let fixture = Fixture::new();
    let target = fixture.libraries.join("libvulkan.so.1.0");
    assert!(open_system_loader(&fixture.layout()).is_ok());
    File::create(&target)
        .unwrap()
        .set_len(MAX_LOADER + 1)
        .unwrap();
    assert!(open_system_loader(&fixture.layout()).is_err());
    std::fs::write(&target, []).unwrap();
    assert!(open_system_loader(&fixture.layout()).is_err());
    std::fs::write(&target, b"trusted").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(open_system_loader(&fixture.layout()).is_err());
    std::fs::remove_file(&target).unwrap();
    assert!(open_system_loader(&fixture.layout()).is_err());
    std::fs::create_dir(&target).unwrap();
    assert!(open_system_loader(&fixture.layout()).is_err());
    std::fs::remove_dir(&target).unwrap();
    std::fs::write(fixture.root.join("outside.so"), b"not admitted").unwrap();
    symlink(fixture.root.join("outside.so"), &target).unwrap();
    assert!(
        matches!(open_system_loader(&fixture.layout()), Err(WebError::IsolationUnavailable(reason)) if reason == "hardware WebGL: library escaped system library root")
    );
}

/// Regression: the software profile once bound the whole runtime with no loader
/// in ANGLE's module directory, so SwiftShader never initialised (Vulkan -3) and
/// the helper exited 1. It now gets the same projection, confined to SwiftShader.
#[test]
fn software_profile_projects_adjacent_loader_confined_to_bundled_swiftshader() {
    let fixture = Fixture::new();
    let software = super::super::SoftwareRenderer {
        loader: open_system_loader(&fixture.layout()).unwrap().file,
    };
    let mut command = Command::new("/usr/bin/bwrap");
    let files = software.mount(&mut command, &fixture.runtime).unwrap();
    let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
    let loader = args
        .windows(3)
        .find(|a| a[0] == "--ro-bind-fd" && a[2] == "/runtime/libvulkan.so.1")
        .expect("loader adjacent to ANGLE in /runtime");
    let fd: i32 = loader[1].parse().unwrap();
    let retained = files.iter().find(|f| f.as_raw_fd() == fd).unwrap();
    let expected = fixture.libraries.join("libvulkan.so.1").metadata().unwrap();
    let actual = retained.metadata().unwrap();
    assert_eq!(
        (actual.dev(), actual.ino()),
        (expected.dev(), expected.ino())
    );
    assert!(
        !args
            .windows(2)
            .any(|a| a[0] == "--ro-bind" && a[1] == "/runtime")
            && !args.iter().any(|a| *a == fixture.runtime.to_str().unwrap()),
        "no whole-runtime bind: {args:?}"
    );
    let env: Vec<_> = args
        .windows(3)
        .filter(|a| a[0] == "--setenv")
        .map(|a| (a[1], a[2]))
        .collect();
    assert_eq!(
        env,
        [
            ("VK_DRIVER_FILES", super::super::SOFTWARE_ICD),
            ("VK_LOADER_LAYERS_DISABLE", "~implicit~"),
        ]
    );
    assert!(super::super::SOFTWARE_ICD.ends_with(FILES[9]));
}

/// Without a trusted system loader the software renderer is a typed refusal whose
/// text names the cause; wlr-app reports it as the output's `last_failure`.
#[test]
fn software_renderer_without_loader_is_a_named_isolation_refusal() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.libraries.join("libvulkan.so.1")).unwrap();
    let error = super::super::SoftwareRenderer::open(&fixture.layout()).unwrap_err();
    assert!(matches!(error, WebError::IsolationUnavailable(_)));
    assert_eq!(
        error.to_string(),
        "browser isolation unavailable: software renderer: system Vulkan loader libvulkan.so.1 not found"
    );
}
