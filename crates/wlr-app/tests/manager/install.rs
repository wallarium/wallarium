//! Installation helper paths (decisions `packaging/worker-paths-install-property`, `packaging/untrusted-path-type-unavailable`): which install.json is
//! read, how each path is admitted, and what status and workers see.
use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A private temporary tree with a fixture bundle: user-owned 0700
/// executables and a 0700 CEF runtime directory.
struct Tree(PathBuf);
impl Tree {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-install-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        for dir in ["bundle", "bundle/bin", "bundle/cef", "user", "system"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(dir))
                .unwrap();
        }
        for name in [
            "wlr-shader-worker",
            "wlr-script-worker",
            "wlr-cef-helper",
            "wlr-video-hwdec",
        ] {
            let path = root.join("bundle/bin").join(name);
            fs::write(&path, b"\x7fELF fixture").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            root.join("bundle/cef/libcef.so"),
            cef_runtime::fixture_library(true),
        )
        .unwrap();
        Self(root)
    }
    fn bin(&self, name: &str) -> PathBuf {
        self.0.join("bundle/bin").join(name)
    }
    fn complete(&self) -> Value {
        json!({"version":2,"service_unit":"wallarium.service",
            "engine":self.bin("wallarium"),
            "workers":{"shader":self.bin("wlr-shader-worker"),"script":self.bin("wlr-script-worker"),
                "cef_helper":self.bin("wlr-cef-helper"),"video_hwdec":self.bin("wlr-video-hwdec")},
            "cef_runtime":self.0.join("bundle/cef")})
    }
    fn write(&self, place: &str, value: &Value) -> PathBuf {
        let path = if place == "system" {
            self.0
                .join("system")
                .join(wlr_host_env::SYSTEM_INSTALL_FILE)
        } else {
            self.0.join("user/install.json")
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
        path
    }
    fn user(&self) -> Option<PathBuf> {
        Some(self.0.join("user/install.json"))
    }
    fn locate(&self) -> Installation {
        Installation::locate_in(
            &wlr_host_env::InstallCandidates::new(self.user(), &self.0.join("system")),
            uid(),
        )
    }
}
impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn code(status: &KindStatus) -> Option<UnavailableCode> {
    status.code
}

#[test]
fn a_complete_file_makes_scene_and_web_available_and_hands_workers_their_paths() {
    let tree = Tree::new();
    let path = tree.write("user", &tree.complete());
    let installation = tree.locate();
    let status = installation.status();
    assert_eq!(status.source.as_deref(), Some(path.to_str().unwrap()));
    assert!(status.scene.available, "{status:?}");
    assert!(status.web.available, "{status:?}");
    assert_eq!(installation.check(ProjectKind::Scene), Ok(()));
    let scene = installation.bootstrap(Some(ProjectKind::Scene));
    // Hashed once here, at admission: the display process only compares it.
    let identity = crate::shader_cache::WorkerIdentity::of(
        &crate::trusted_worker::Executable::open(&tree.bin("wlr-shader-worker")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        scene,
        json!({"shader_worker":tree.bin("wlr-shader-worker"),
            "shader_worker_identity":identity.to_string(),
            "script_worker":tree.bin("wlr-script-worker")})
    );
    let web = installation.bootstrap(Some(ProjectKind::Web));
    assert_eq!(
        web,
        json!({"web_helper":tree.bin("wlr-cef-helper"),"web_runtime":tree.0.join("bundle/cef")})
    );
    let video = installation.bootstrap(Some(ProjectKind::Video));
    assert_eq!(video, json!({"video_hwdec":tree.bin("wlr-video-hwdec")}));
    assert_eq!(installation.bootstrap(None), json!({}));
    assert!(
        installation.summary().ends_with("; video-hwdec available"),
        "{}",
        installation.summary()
    );
    // What a worker reads back from its bootstrap.
    let paths = WorkerPaths::from_bootstrap(&scene).unwrap();
    assert_eq!(paths.shader_worker_identity, Some(identity));
    assert_eq!(paths.script_worker, Some(tree.bin("wlr-script-worker")));
    assert_eq!(paths.web_helper, None);
    assert_eq!(paths.video_hwdec, None);
    let paths = WorkerPaths::from_bootstrap(&video).unwrap();
    assert_eq!(paths.video_hwdec, Some(tree.bin("wlr-video-hwdec")));
    assert_eq!(paths.shader_worker, None);
}

/// The VA-API decode helper is optional (decision
/// `video/vaapi-helper-install-binary`): missing or refused, Video stays
/// available and decodes on the CPU; the journal line at `serve` says why,
/// and the Video worker gets no helper path.
#[test]
fn video_without_its_decode_helper_stays_available_and_the_journal_says_why() {
    let tree = Tree::new();
    let mut file = tree.complete();
    file["workers"]
        .as_object_mut()
        .unwrap()
        .remove("video_hwdec");
    tree.write("user", &file);
    let installation = tree.locate();
    assert_eq!(installation.check(ProjectKind::Video), Ok(()));
    assert_eq!(installation.bootstrap(Some(ProjectKind::Video)), json!({}));
    let summary = installation.summary();
    assert!(
        summary.contains("video-hwdec unavailable (path-missing)")
            && summary.contains("no workers.video_hwdec"),
        "{summary}"
    );
    let status = installation.status();
    assert!(status.scene.available && status.web.available, "{status:?}");

    // A group-writable helper fails the trust rules; nothing else changes.
    tree.write("user", &tree.complete());
    fs::set_permissions(
        tree.bin("wlr-video-hwdec"),
        fs::Permissions::from_mode(0o720),
    )
    .unwrap();
    let installation = tree.locate();
    assert_eq!(installation.check(ProjectKind::Video), Ok(()));
    assert_eq!(installation.bootstrap(Some(ProjectKind::Video)), json!({}));
    assert!(
        installation
            .summary()
            .contains("video-hwdec unavailable (untrusted)"),
        "{}",
        installation.summary()
    );
    assert!(installation.status().scene.available);
}

/// Platform decision `packaging/system-install-json`: the user's file wins whole; the system one is the
/// fallback; a broken user file never falls through to the system one.
#[test]
fn user_file_wins_whole_and_system_file_is_the_fallback() {
    let tree = Tree::new();
    let system = tree.write("system", &tree.complete());
    let fallback = tree.locate();
    assert_eq!(
        fallback.status().source.as_deref(),
        Some(system.to_str().unwrap())
    );
    assert!(fallback.status().scene.available);
    // A user file without workers is taken whole: no merge with the system one.
    let user = tree.write("user", &json!({"version":2,"service_unit":null}));
    let status = tree.locate().status();
    assert_eq!(status.source.as_deref(), Some(user.to_str().unwrap()));
    assert_eq!(code(&status.scene), Some(UnavailableCode::PathMissing));
    assert_eq!(code(&status.web), Some(UnavailableCode::PathMissing));
    // A user file that is not understood is an error of that file.
    fs::write(&user, b"{not json").unwrap();
    let status = tree.locate().status();
    assert_eq!(status.source.as_deref(), Some(user.to_str().unwrap()));
    assert_eq!(
        code(&status.scene),
        Some(UnavailableCode::InstallFileInvalid)
    );
    assert!(status.scene.reason.as_deref().unwrap().contains("not JSON"));
    // Neither file: every searched place is named.
    fs::remove_file(&user).unwrap();
    fs::remove_file(&system).unwrap();
    let status = tree.locate().status();
    assert_eq!(status.source, None);
    assert_eq!(code(&status.scene), Some(UnavailableCode::NoInstallFile));
    let reason = status.scene.reason.unwrap();
    assert!(
        reason.contains("user/install.json") && reason.contains("usr/share"),
        "{reason}"
    );
}

#[test]
fn whole_file_rules_match_the_gui_reader() {
    let tree = Tree::new();
    let mut cases = Vec::new();
    for (key, value) in [
        ("version", json!(1)),
        ("service_unit", json!(5)),
        ("engine", json!("relative/engine")),
        ("workers", json!(["/a"])),
        ("cef_runtime", json!("/a/../cef")),
    ] {
        let mut bad = tree.complete();
        bad[key] = value;
        cases.push((key, bad));
    }
    let mut relative = tree.complete();
    relative["workers"]["script"] = json!("wlr-script-worker");
    cases.push(("workers.script", relative));
    let mut missing = tree.complete();
    missing.as_object_mut().unwrap().remove("service_unit");
    cases.push(("no service_unit", missing));
    for (case, bad) in cases {
        tree.write("user", &bad);
        let status = tree.locate().status();
        assert_eq!(
            code(&status.scene),
            Some(UnavailableCode::InstallFileInvalid),
            "{case}: {status:?}"
        );
        assert_eq!(
            code(&status.web),
            Some(UnavailableCode::InstallFileInvalid),
            "{case}"
        );
    }
}

/// Decision `packaging/install-record-shared-reader`: an unknown key, at the
/// top or inside `workers`, or a repeated key, makes the file not understood —
/// a new field is a new schema version.
#[test]
fn unknown_or_repeated_keys_make_the_file_invalid() {
    let tree = Tree::new();
    let mut top = tree.complete();
    top["future"] = json!({"x":1});
    let mut worker = tree.complete();
    worker["workers"]["future"] = json!("/x");
    for (case, bad) in [("future", top), ("workers.future", worker)] {
        tree.write("user", &bad);
        let status = tree.locate().status();
        assert_eq!(
            code(&status.scene),
            Some(UnavailableCode::InstallFileInvalid),
            "{case}: {status:?}"
        );
        assert_eq!(
            code(&status.web),
            Some(UnavailableCode::InstallFileInvalid),
            "{case}"
        );
        let reason = status.scene.reason.unwrap();
        assert!(reason.contains("unknown field"), "{case}: {reason}");
    }
    let path = tree.write("user", &tree.complete());
    let text = fs::read_to_string(&path).unwrap();
    let repeated = text.replacen('{', r#"{"service_unit":null,"#, 1);
    fs::write(&path, repeated).unwrap();
    assert_eq!(
        code(&tree.locate().status().scene),
        Some(UnavailableCode::InstallFileInvalid)
    );
}

/// The installation file itself must be a regular file: a symbolic link in its
/// place is selected (no fall-through to the system file) and refused.
#[test]
fn a_symbolic_link_in_place_of_the_file_is_invalid() {
    let tree = Tree::new();
    tree.write("system", &tree.complete());
    let target = tree.0.join("bundle/install.json");
    fs::write(&target, serde_json::to_vec(&tree.complete()).unwrap()).unwrap();
    let link = tree.user().unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let status = tree.locate().status();
    assert_eq!(status.source.as_deref(), Some(link.to_str().unwrap()));
    assert_eq!(
        code(&status.scene),
        Some(UnavailableCode::InstallFileInvalid)
    );
    assert!(
        status
            .scene
            .reason
            .as_deref()
            .unwrap()
            .contains("not a regular file")
    );
}

#[test]
fn each_kind_is_unavailable_with_its_own_code_and_path() {
    let tree = Tree::new();
    // No script worker: Scene is path-missing, Web is unaffected.
    let mut no_script = tree.complete();
    no_script["workers"]
        .as_object_mut()
        .unwrap()
        .remove("script");
    tree.write("user", &no_script);
    let installation = tree.locate();
    let status = installation.status();
    assert_eq!(code(&status.scene), Some(UnavailableCode::PathMissing));
    assert!(
        status
            .scene
            .reason
            .as_deref()
            .unwrap()
            .contains("workers.script")
    );
    assert!(status.web.available);
    let why = installation.check(ProjectKind::Scene).unwrap_err();
    let refusal = Installation::refusal(ProjectKind::Scene, &why);
    assert!(
        refusal.starts_with("scene wallpapers are unavailable (path-missing)"),
        "{refusal}"
    );
    assert_eq!(installation.check(ProjectKind::Video), Ok(()));
    assert_eq!(installation.bootstrap(Some(ProjectKind::Scene)), json!({}));
    // A group/world-writable worker fails the trust rules (decision `platform/trusted-external-tool`).
    tree.write("user", &tree.complete());
    fs::set_permissions(
        tree.bin("wlr-shader-worker"),
        fs::Permissions::from_mode(0o720),
    )
    .unwrap();
    let status = tree.locate().status();
    assert_eq!(code(&status.scene), Some(UnavailableCode::Untrusted));
    assert!(
        status
            .scene
            .reason
            .as_deref()
            .unwrap()
            .contains("workers.shader")
    );
    fs::set_permissions(
        tree.bin("wlr-shader-worker"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    // A worker that does not exist.
    let mut gone = tree.complete();
    gone["workers"]["shader"] = json!(tree.bin("wlr-shader-worker-gone"));
    tree.write("user", &gone);
    assert_eq!(
        code(&tree.locate().status().scene),
        Some(UnavailableCode::NotFound)
    );
}

/// The package's system file names `cef_runtime` from an optional package
/// (cef158-bin): without it Web is unavailable with the reason, Scene runs.
#[test]
fn a_missing_cef_runtime_makes_only_web_unavailable() {
    let tree = Tree::new();
    let mut file = tree.complete();
    file["cef_runtime"] = json!(tree.0.join("bundle/cef158-not-installed"));
    let system = tree.write("system", &file);
    let installation = tree.locate();
    let status = installation.status();
    assert_eq!(status.source.as_deref(), Some(system.to_str().unwrap()));
    assert!(status.scene.available, "{status:?}");
    assert!(!status.web.available);
    assert_eq!(code(&status.web), Some(UnavailableCode::RuntimeMissing));
    assert!(
        status
            .web
            .reason
            .as_deref()
            .unwrap()
            .contains("cef_runtime")
    );
    let why = installation.check(ProjectKind::Web).unwrap_err();
    assert!(
        Installation::refusal(ProjectKind::Web, &why)
            .starts_with("web wallpapers are unavailable (runtime-missing)")
    );
    // A runtime that is a group-writable directory is untrusted.
    fs::set_permissions(tree.0.join("bundle/cef"), fs::Permissions::from_mode(0o770)).unwrap();
    tree.write("system", &tree.complete());
    assert_eq!(
        code(&tree.locate().status().web),
        Some(UnavailableCode::Untrusted)
    );
    // No cef_runtime at all.
    let mut absent = tree.complete();
    absent.as_object_mut().unwrap().remove("cef_runtime");
    tree.write("system", &absent);
    assert_eq!(
        code(&tree.locate().status().web),
        Some(UnavailableCode::RuntimeMissing)
    );
    // A missing helper is a fault of the installation, whatever the runtime.
    fs::remove_file(tree.0.join("bundle/bin/wlr-cef-helper")).unwrap();
    assert_eq!(
        code(&tree.locate().status().web),
        Some(UnavailableCode::NotFound)
    );
}

/// An update with `--no-cef` leaves the runtime of the earlier release in the file; the helper would
/// stop at its start with that one.
#[test]
fn a_cef_runtime_of_another_version_makes_only_web_unavailable() {
    let tree = Tree::new();
    let library = tree.0.join("bundle/cef/libcef.so");
    fs::write(&library, cef_runtime::fixture_library(false)).unwrap();
    tree.write("user", &tree.complete());
    let installation = tree.locate();
    let status = installation.status();
    assert!(status.scene.available, "{status:?}");
    assert_eq!(code(&status.web), Some(UnavailableCode::WrongVersion));
    let why = installation.check(ProjectKind::Web).unwrap_err();
    let refusal = Installation::refusal(ProjectKind::Web, &why);
    assert!(
        refusal.starts_with("web wallpapers are unavailable (wrong-version): "),
        "{refusal}"
    );
    assert!(
        refusal
            .ends_with("libcef.so is another version; Web wallpapers need the CEF 158.0.7 runtime"),
        "{refusal}"
    );
    assert_eq!(installation.bootstrap(Some(ProjectKind::Web)), json!({}));
    // An empty directory is no runtime at all.
    fs::remove_file(&library).unwrap();
    assert_eq!(
        code(&tree.locate().status().web),
        Some(UnavailableCode::RuntimeMissing)
    );
}

/// The AUR package's `/usr/share/wallarium/install.json`, exactly as its PKGBUILD renders
/// it from this template (audit 2026-11-23 C2: a package file without `workers` and `cef_runtime`
/// left Scene and Web `path-missing`).
#[cfg(target_os = "linux")]
const PACKAGE_INSTALL_JSON: &str =
    include_str!("../../../../packaging/aur/wallarium-git/install.json.in");

/// The package's install.json admits Scene and Web when its layout is in place.
/// The test substitutes its fixture directory for `@LIBDIR@`.
/// The root-owned `/usr/lib` admission rule is tested in `wlr-host-env`.
#[cfg(target_os = "linux")]
#[test]
fn aur_package_install_json_admits_scene_and_web() {
    let tree = Tree::new();
    let libdir = tree.0.join("usr/lib/wallarium");
    for dir in ["usr", "usr/lib", "usr/lib/wallarium"] {
        fs::DirBuilder::new()
            .mode(0o755)
            .create(tree.0.join(dir))
            .unwrap();
    }
    for dir in ["bin", "cef158"] {
        fs::DirBuilder::new()
            .mode(0o755)
            .create(libdir.join(dir))
            .unwrap();
    }
    for name in [
        "wlr-shader-worker",
        "wlr-script-worker",
        "wlr-cef-helper",
        "wlr-video-hwdec",
    ] {
        let path = libdir.join("bin").join(name);
        fs::write(&path, b"\x7fELF fixture").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        libdir.join("cef158/libcef.so"),
        cef_runtime::fixture_library(true),
    )
    .unwrap();
    let text = PACKAGE_INSTALL_JSON.replace("@LIBDIR@", libdir.to_str().unwrap());
    assert!(!text.contains('@'), "unsubstituted placeholder: {text}");
    let system = tree
        .0
        .join("system")
        .join(wlr_host_env::SYSTEM_INSTALL_FILE);
    fs::create_dir_all(system.parent().unwrap()).unwrap();
    fs::write(&system, &text).unwrap();

    let installation = tree.locate();
    let status = installation.status();
    assert_eq!(status.source.as_deref(), Some(system.to_str().unwrap()));
    assert!(status.scene.available, "{status:?}");
    assert!(status.web.available, "{status:?}");
    let mut scene = installation.bootstrap(Some(ProjectKind::Scene));
    assert!(
        scene["shader_worker_identity"].is_string(),
        "the admitted shader worker is hashed: {scene}"
    );
    scene
        .as_object_mut()
        .unwrap()
        .remove("shader_worker_identity");
    assert_eq!(
        scene,
        json!({"shader_worker":libdir.join("bin/wlr-shader-worker"),
            "script_worker":libdir.join("bin/wlr-script-worker")})
    );
    assert_eq!(
        installation.bootstrap(Some(ProjectKind::Web)),
        json!({"web_helper":libdir.join("bin/wlr-cef-helper"),"web_runtime":libdir.join("cef158")})
    );
    assert_eq!(
        installation.bootstrap(Some(ProjectKind::Video)),
        json!({"video_hwdec":libdir.join("bin/wlr-video-hwdec")})
    );
}

#[cfg(target_os = "linux")]
#[test]
fn macos_installer_record_admits_scene_worker_paths() {
    use std::path::Path;
    use wlr_host_env::{InstallRecord, ServiceNaming};

    let script = include_str!("../../../../packaging/macos/install.sh");
    let label = script
        .lines()
        .find_map(|line| line.strip_prefix("LABEL="))
        .expect("the installer sets its launchd label");
    assert!(ServiceNaming::LaunchdLabel.admits(label), "{label}");

    let format = script
        .lines()
        .filter_map(|line| line.strip_prefix("printf '"))
        .find(|line| line.starts_with(r#"{"version":"#))
        .and_then(|line| line.split_once('\''))
        .and_then(|(format, _)| format.strip_suffix(r"\n"))
        .expect("the installer prints install.json with a single printf format");
    // Use a systemd name in the shared reader on Linux. The launchd label is checked above.
    let unit = format!("{label}.service");
    let launcher = "/bundle/wallarium-session";
    let engine = "/bundle/bin/wallarium";
    let shader = "/bundle/bin/wlr-shader-worker";
    let script_worker = "/bundle/bin/wlr-script-worker";
    let mut text = format.to_owned();
    for value in [unit.as_str(), launcher, engine, shader, script_worker] {
        assert!(text.contains("%s"), "missing placeholder in {format}");
        text = text.replacen("%s", value, 1);
    }
    assert!(!text.contains("%s"), "unsubstituted placeholder in {text}");
    let record = InstallRecord::from_json(text.as_bytes()).expect("schema 1 install record");
    assert_eq!(record.service_unit(), Some(unit.as_str()));
    assert_eq!(record.launcher(), Some(Path::new(launcher)));
    assert_eq!(record.engine(), Some(Path::new(engine)));
    assert_eq!(record.workers().shader(), Some(Path::new(shader)));
    assert_eq!(record.workers().script(), Some(Path::new(script_worker)));
}

#[test]
fn status_wire_form_names_codes_in_kebab_case() {
    let tree = Tree::new();
    let mut file = tree.complete();
    file["workers"].as_object_mut().unwrap().remove("shader");
    tree.write("user", &file);
    let wire = serde_json::to_value(tree.locate().status()).unwrap();
    assert_eq!(wire["scene"]["available"], false);
    assert_eq!(wire["scene"]["code"], "path-missing");
    assert_eq!(wire["web"], json!({"available":true}));
    assert!(
        Installation::unconfigured()
            .check(ProjectKind::Scene)
            .is_err()
    );
}

#[test]
fn worker_paths_from_a_bootstrap_are_closed_and_absolute() {
    assert_eq!(
        WorkerPaths::from_bootstrap(&Value::Null).unwrap(),
        WorkerPaths::default()
    );
    assert!(WorkerPaths::from_bootstrap(&json!({"script_worker":"relative"})).is_err());
    assert!(WorkerPaths::from_bootstrap(&json!({"helper":"/x"})).is_err());
    assert!(WorkerPaths::from_bootstrap(&json!(["/x"])).is_err());
    let paths =
        WorkerPaths::from_bootstrap(&json!({"web_helper":"/b/h","web_runtime":"/b/cef"})).unwrap();
    assert_eq!(paths.web_runtime, Some(PathBuf::from("/b/cef")));
    let paths = WorkerPaths::from_bootstrap(&json!({"video_hwdec":"/b/v"})).unwrap();
    assert_eq!(paths.video_hwdec, Some(PathBuf::from("/b/v")));
    assert!(WorkerPaths::from_bootstrap(&json!({"video_hwdec":"b/v"})).is_err());
    // An identity names the shader worker beside it and is well formed.
    let identity = format!("{}:1:2:3:4.5:6.7", "ab".repeat(32));
    let paths = WorkerPaths::from_bootstrap(
        &json!({"shader_worker":"/b/s","shader_worker_identity":identity}),
    )
    .unwrap();
    assert_eq!(
        paths
            .shader_worker_identity
            .map(|identity| identity.to_string()),
        Some(identity.clone())
    );
    assert!(WorkerPaths::from_bootstrap(&json!({"shader_worker_identity":identity})).is_err());
    assert!(
        WorkerPaths::from_bootstrap(
            &json!({"shader_worker":"/b/s","shader_worker_identity":"ab:1"})
        )
        .is_err()
    );
}
