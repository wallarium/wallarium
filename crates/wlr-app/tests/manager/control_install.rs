//! P0 2026-11-20 regression (decisions `packaging/worker-paths-install-property`, `packaging/untrusted-path-type-unavailable`): assignments from the GUI
//! carry no worker paths; the manager gives every Scene worker the shader and
//! SceneScript workers of its installation. Before, a Scene with a property
//! module started without `--script-worker` and showed a black screen
//! ("scene property modules require an explicit --script-worker").
//!
//! The path checked is the real one up to the process boundary: control request →
//! manager preflight → worker bootstrap message (recorded by a fake engine) →
//! the `background` argv the worker builds from it (`arguments`).

use super::properties::refused;
use super::shared::install_group;
use super::*;
use wlr_control::protocol::UnavailableCode;

/// A Scene whose image origin is driven by a SceneScript property module:
/// the kind that needs `--script-worker` (synthetic, no Steam assets).
pub(super) fn scripted_scene(fixture: &Fixture, output: &str) -> Assignment {
    let assignment = fixture.assignment(output);
    fs::write(
        assignment.project.join("scene.json"),
        serde_json::to_vec(
            &json!({"general":{"orthogonalprojection":{"width":64,"height":64}},
            "objects":[{"image":"models/sq.json","size":"8 8","origin":{"value":"8 16 0",
                "script":"'use strict';\nexport function update(value) { return value; }"}}]}),
        )
        .unwrap(),
    )
    .unwrap();
    assignment
}

/// The bootstrap the recording engine saved, waiting for the worker.
fn bootstrap(root: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = fs::read_dir(root).unwrap().find_map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name()?.to_str()?.to_owned();
            (name.starts_with("bootstrap-") && name.ends_with(".json")).then_some(path)
        });
        if let Some(path) = found {
            return serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        }
        assert!(Instant::now() < deadline, "no worker bootstrap recorded");
        thread::sleep(Duration::from_millis(20));
    }
}

/// What the worker process runs: its assignment from the bootstrap config
/// plus the installation paths in it, as `manager worker` builds the argv.
fn worker_argv(message: &Value) -> Vec<String> {
    let RuntimeConfig::Independent(config) =
        RuntimeConfig::parse(&serde_json::to_vec(&message["config"]).unwrap()).unwrap()
    else {
        panic!("independent worker config");
    };
    let paths = install::WorkerPaths::from_bootstrap(&message["installation"]).unwrap();
    arguments(
        &config.assignments[0],
        &Default::default(),
        &paths,
        message["pointer"].as_bool().unwrap(),
    )
    .unwrap()
}

fn pair(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
}

/// The Video worker gets the installation's VA-API decode helper as
/// `--video-hwdec` (decision `video/vaapi-helper-install-binary`); a worker of
/// another kind never does.
#[test]
fn a_video_worker_gets_the_installation_decode_helper() {
    let fixture = Fixture::new();
    let installation = install::Installation::fixture(&fixture.root);
    let assignment = fixture.assignment("DP-1");
    let argv = |kind| {
        let paths =
            install::WorkerPaths::from_bootstrap(&installation.bootstrap(Some(kind))).unwrap();
        arguments(&assignment, &Default::default(), &paths, true).unwrap()
    };
    assert_eq!(
        pair(&argv(wlr_content::ProjectKind::Video), "--video-hwdec").map(PathBuf::from),
        Some(fixture.root.join("bin/wlr-video-hwdec"))
    );
    for kind in [
        wlr_content::ProjectKind::Scene,
        wlr_content::ProjectKind::Web,
    ] {
        assert_eq!(pair(&argv(kind), "--video-hwdec"), None, "{kind:?}");
    }
}

/// Stops the fake workers and lets them be reaped before cleanup.
fn finish(fixture: &mut Fixture, harness: Harness) {
    harness
        .client()
        .request(Request::Stop { outputs: None })
        .unwrap();
    fixture.server = harness.finish();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}

/// (a) `set-assignment` from the GUI, no paths: the worker gets the
/// installation's script and shader workers.
#[test]
fn set_assignment_without_paths_gives_the_scene_worker_the_installation_workers() {
    let mut fixture = Fixture::new();
    fixture.server.engine = recording_engine(&fixture.root);
    let scene = scripted_scene(&fixture, "DP-1");
    let request = wire(&scene);
    let on_wire = serde_json::to_value(&request).unwrap();
    assert!(on_wire.get("shader_worker").is_none() && on_wire.get("script_worker").is_none());
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let Reply::Accepted { status, .. } = harness
        .client()
        .request(Request::set_assignment(request).unwrap())
        .unwrap()
    else {
        panic!("accepted");
    };
    let installation = status.installation;
    assert!(installation.scene.available);
    let message = bootstrap(&fixture.root);
    let script = fixture.root.join("bin/wlr-script-worker");
    let shader = fixture.root.join("bin/wlr-shader-worker");
    assert_eq!(message["installation"]["script_worker"], json!(script));
    assert_eq!(message["installation"]["shader_worker"], json!(shader));
    let argv = worker_argv(&message);
    assert_eq!(pair(&argv, "--script-worker").as_deref(), script.to_str());
    assert_eq!(pair(&argv, "--shader-worker").as_deref(), shader.to_str());
    // Worker paths are installation settings.
    finish(&mut fixture, harness);
    let saved = fixture.server.store.read().unwrap().unwrap();
    let text = String::from_utf8(saved).unwrap();
    assert!(!text.contains("wlr-script-worker"), "{text}");
}

/// `fit` from the GUI reaches the display process: a `set-assignment` with
/// `contain` (or a `cover` position) is accepted and the worker's argv
/// carries `--fit contain` (`--position X,Y`); the default adds neither.
#[test]
fn set_assignment_fit_reaches_the_worker_argv() {
    use wlr_control::protocol::{Fit, Position};
    let cases: [(Fit, Position, &[&str]); 3] = [
        (Fit::Contain, Position::CENTER, &["--fit", "contain"]),
        (Fit::Stretch, Position::CENTER, &["--fit", "stretch"]),
        (
            Fit::Cover,
            Position::new(0.25, 1.0).unwrap(),
            &["--position", "0.25,1"],
        ),
    ];
    for (fit, position, expected) in cases {
        let mut fixture = Fixture::new();
        fixture.server.engine = recording_engine(&fixture.root);
        let scene = scripted_scene(&fixture, "DP-1");
        let mut request = wire(&scene);
        request.fit = fit.clone();
        request.position = position;
        let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
        let reply = harness
            .client()
            .request(Request::set_assignment(request).unwrap())
            .unwrap();
        assert!(matches!(reply, Reply::Accepted { .. }), "{fit}: {reply:?}");
        let argv = worker_argv(&bootstrap(&fixture.root));
        let placement: Vec<&str> = argv
            .windows(2)
            .filter(|pair| pair[0] == "--fit" || pair[0] == "--position")
            .flat_map(|pair| [pair[0].as_str(), pair[1].as_str()])
            .collect();
        assert_eq!(placement, expected, "{fit} {position}");
        finish(&mut fixture, harness);
    }
}

/// A Shared Scene with live scripts reaches the delegated-service check
/// once its installation supplies the workers. Its root's bootstrap
/// passes the script worker to the process that runs the Scene.
#[test]
fn shared_process_change_needs_and_gets_the_installation_workers() {
    let mut fixture = Fixture::new();
    install_group(&mut fixture);
    // A scene with live SceneScript: the Shared process runs its script
    // worker (decision `shared/live-scenescript-in-shared`).
    let scripted = scripted_scene(&fixture, "C");
    let mut next = fixture.server.desired_edit();
    for name in ["A", "B"] {
        let mut changed = scripted.clone();
        changed.output = name.into();
        next.assignments.insert(name.into(), changed);
    }
    let touched = ["A", "B"].map(String::from).into();
    // Without an installation: the documented code, before any capability.
    fixture.server.installation = install::Installation::unconfigured();
    let error = fixture
        .server
        .check_transition(
            crate::manager_runtime::Activation::Apply,
            &next,
            &touched,
            &Default::default(),
            &Default::default(),
        )
        .unwrap_err();
    let error = super::super::control::error_body(&error, false);
    assert_eq!(error.code, ErrorCode::PreflightFailed, "{error:?}");
    assert!(
        error
            .message
            .starts_with("scene wallpapers are unavailable (no-install-file)"),
        "{error:?}"
    );
    // With it the change reaches the Shared capability check (delegated-v1
    // in this CPU fixture).
    fixture.server.installation = install::Installation::fixture(&fixture.root);
    let error = fixture
        .server
        .check_transition(
            crate::manager_runtime::Activation::Apply,
            &next,
            &touched,
            &Default::default(),
            &Default::default(),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("delegated-v1"), "{error:#}");
    // The group root's bootstrap (manager side) and its argv (worker side,
    // the first member's assignment as `manager worker` takes it).
    let mut owner = scripted;
    owner.output = "@shared:desk".into();
    let mut message = json!({});
    fixture.server.add_installation(&owner, &mut message);
    let paths = install::WorkerPaths::from_bootstrap(&message["installation"]).unwrap();
    let argv = arguments(&owner, &Default::default(), &paths, true).unwrap();
    assert_eq!(
        pair(&argv, "--script-worker").map(PathBuf::from),
        Some(fixture.root.join("bin/wlr-script-worker"))
    );
}

/// GNOME older than 49 has no window tags: the request is refused with the
/// reason and starts no process (decision
/// `platform/gnome-desktop-window-and-extension`).
#[cfg(target_os = "linux")]
#[test]
fn a_gnome_that_cannot_show_a_background_refuses_the_request() {
    use super::super::desktop_signals::{Compositor, Environment, Signals};

    let mut fixture = Fixture::new();
    fixture.server.engine = recording_engine(&fixture.root);
    let mut environment = Environment::none();
    environment.compositor = Some(Compositor::from(wlr_platform::CompositorDetection {
        profile: wlr_platform::CompositorProfile::Mutter,
        source: wlr_platform::ProfileSource::Registry,
        probe_error: None,
        foreign_toplevel: false,
        window_tags: Some(false),
        lock_notify: false,
    }));
    fixture.server.signals = Signals::new(environment);
    let assignment = wire(&fixture.assignment("DP-1"));
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let error = refused(client.request(Request::set_assignment(assignment).unwrap()));
    assert_eq!(error.code, ErrorCode::DesktopUnsupported, "{error:?}");
    assert!(error.message.contains("GNOME 49 or newer"), "{error:?}");
    fixture.server = harness.finish();
    assert!(
        fs::read_dir(&fixture.root).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("bootstrap-")),
        "a refused request starts no worker"
    );
}

/// An unavailable kind is a clear refusal and a status entry, never a worker
/// that fails on its own (decision `packaging/untrusted-path-type-unavailable`).
#[test]
fn unavailable_scene_is_refused_with_the_code_in_status() {
    let mut fixture = Fixture::new();
    fixture.server.engine = recording_engine(&fixture.root);
    fixture.server.installation = install::Installation::unconfigured();
    let scene = scripted_scene(&fixture, "DP-1");
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let error = refused(client.request(Request::set_assignment(wire(&scene)).unwrap()));
    assert_eq!(error.code, ErrorCode::PreflightFailed, "{error:?}");
    assert!(error.message.contains("scene wallpapers are unavailable"));
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    let installation = status.installation;
    assert!(!installation.scene.available);
    assert_eq!(
        installation.scene.code,
        Some(UnavailableCode::NoInstallFile)
    );
    assert!(installation.scene.reason.is_some());
    fixture.server = harness.finish();
    assert!(
        fs::read_dir(&fixture.root).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("bootstrap-")),
        "no worker was started"
    );
}

/// Restoring current saved intent starts with the installation's workers.
#[test]
fn restore_of_current_intent_starts_with_the_installation_workers() {
    let mut fixture = Fixture::new();
    let scene = scripted_scene(&fixture, "DP-1");
    let desired = json!({"version":11,"assignments":[{"output":"DP-1","project":scene.project}]});
    let empty = json!({"version":11,"assignments":[]});
    let saved = json!({"version":crate::config::STORE_VERSION,"revision":3,"confirmed":empty,"previous_confirmed":empty,
        "desired":desired,"enabled":["DP-1"],"runtime_active":false,"failures":{}});
    fixture
        .server
        .store
        .replace(&serde_json::to_vec(&saved).unwrap())
        .unwrap();
    // A new manager on that Store, as `serve` builds it.
    let directory = fixture.server.directory.clone();
    let spare = fixture.root.join("spare-restore");
    let placeholder = Server::restore(
        Store::open(&spare).unwrap(),
        &spare,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    let mut server = Server::restore(
        Store::reopen(&directory).unwrap(),
        &directory,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    server.memory_roots = memory_roots(&fixture.root);
    server.installation = install::Installation::fixture(&fixture.root);
    server.engine = recording_engine(&fixture.root);
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .unwrap();
    let message = bootstrap(&fixture.root);
    let script = fixture.root.join("bin/wlr-script-worker");
    assert_eq!(message["installation"]["script_worker"], json!(script));
    let argv = worker_argv(&message);
    assert_eq!(pair(&argv, "--script-worker").as_deref(), script.to_str());
    let stored = String::from_utf8(server.store.read().unwrap().unwrap()).unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(stored["version"], crate::config::STORE_VERSION);
    assert_eq!(stored["desired"]["version"], crate::config::CURRENT_VERSION);
    fixture.server = server;
    crate::manager_runtime::tests::run_accepted(
        &mut fixture.server,
        Request::Stop { outputs: None },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}
