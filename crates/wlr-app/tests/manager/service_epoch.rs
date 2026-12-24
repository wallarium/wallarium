//! Filesystem crash-boundary controls with synthetic kernel/service observations.
//! These observations are deliberately injected, never native service proof.
use super::*;
#[cfg(target_os = "linux")]
use crate::manager_runtime::tests::{memory_roots, write_ample_memory};
use std::{
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    directory: PathBuf,
    #[cfg(target_os = "linux")]
    store: Store,
    clean: Value,
}
impl Fixture {
    fn new() -> Self {
        let directory = crate::memory_dir::root().join(format!(
            "wlr-service-epoch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let store = Store::open(&directory).unwrap();
        let desired:Value = serde_json::from_slice(&Config::parse(br#"{"version":11,"assignments":[{"output":"Scene-A","project":"/fixture/scene","fps":37},{"output":"Scene-B","project":"/fixture/other","fps":21}]}"#).unwrap().encode().unwrap()).unwrap();
        let clean = json!({"version":crate::config::STORE_VERSION,"revision":14,"runtime_active":false,"desired":desired,"confirmed":desired,"previous_confirmed":{"version":11,"assignments":[]},"enabled":["Scene-A","Scene-B"],"failures":{"Scene-B":{"code":"process-exited","message":"old failure remains factual"}}});
        assert!(matches!(
            store.replace(&serde_json::to_vec(&clean).unwrap()).unwrap(),
            Durability::Durable
        ));
        Self {
            directory,
            #[cfg(target_os = "linux")]
            store,
            clean,
        }
    }
    #[cfg(target_os = "linux")]
    fn initial(&self) -> Epoch {
        synthetic_bootstrap(&self.store, &self.directory, 100)
    }
    #[cfg(target_os = "linux")]
    fn document(&self) -> Value {
        serde_json::from_slice(&self.store.read().unwrap().unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

#[cfg(target_os = "linux")]
fn contained(admission: Admission) -> bool {
    matches!(admission, Admission::Contained(_))
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_unsupported_admission_ends_coverage_for_good() {
    // Decision `shared/epoch-covers-video`: Scene and Video inside the service scope are covered;
    // everything else ends coverage with a kebab-case code.
    for (independent, kind, code) in [
        (
            true,
            Some(wlr_content::ProjectKind::Web),
            "unsupported-backend",
        ),
        (true, None, "unsupported-backend"),
        (
            false,
            Some(wlr_content::ProjectKind::Scene),
            "unsupported-uncontained-launch",
        ),
        (
            false,
            Some(wlr_content::ProjectKind::Video),
            "unsupported-uncontained-launch",
        ),
    ] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        for admitted in [
            wlr_content::ProjectKind::Scene,
            wlr_content::ProjectKind::Video,
        ] {
            assert!(matches!(
                epoch
                    .admit_class(true, Some(admitted)),
                Admission::Contained(kind) if kind == admitted
            ));
        }
        assert!(epoch.execstop_coverage().is_ok());
        assert!(!contained(epoch.admit_class(independent, kind)));
        let persisted = epoch.status();
        assert_eq!(persisted["coverage"], code);
        assert!(persisted["unsupported_reason"].as_str().is_some());
        assert_eq!(epoch.status()["coverage"], code);
        assert_eq!(epoch.status()["automatic_supported"], false);
        let refusal = format!("{:#}", epoch.execstop_coverage().unwrap_err());
        assert!(
            refusal.starts_with(&format!(
                "Shared ExecStop service attestation unavailable: {code}: "
            )),
            "{refusal}"
        );
        assert!(!contained(
            epoch.admit_class(true, Some(wlr_content::ProjectKind::Scene))
        ));
        assert_eq!(fixture.document(), fixture.clean);
    }
}

#[test]
fn service_epoch_actual_scene_guard_refuses_mutated_backend_before_dispatch() {
    let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let (control, wire) = crate::manager::WorkerControl::connect(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Web)
            .is_ok(),
        "legacy mode unchanged"
    );
    control
        .set_containment(
            crate::manager::Containment::native(
                false,
                Some(crate::manager::containment::NativeKind::Scene),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Scene)
            .is_ok()
    );
    for kind in [
        wlr_content::ProjectKind::Video,
        wlr_content::ProjectKind::Web,
    ] {
        assert!(
            control.validate_project_kind(kind).is_err(),
            "parent Scene metadata cannot authorize {kind:?}"
        );
    }
    drop(peer);
    let _ = wire.join().unwrap();
}

fn shared_epoch_config(fixture: &Fixture) -> Value {
    let source = fixture.directory.join("scene");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    )
    .unwrap();
    fs::write(source.join("scene.json"), b"{}").unwrap();
    json!({"version":11,"assignments":[
        {"output":"A","project":source,"fps":60},
        {"output":"B","project":source,"fps":30}
    ],"groups":[{"id":"desk","members":["A","B"]}]})
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_shared_typed_admission_and_mixed_unknown_refusal() {
    for case in [
        "shared",
        "mixed",
        "unknown",
        "missing-fence",
        "wrong-group",
        "nondelegated",
    ] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        let mut config = shared_epoch_config(&fixture);
        if case == "nondelegated" {
            epoch.owner.as_mut().unwrap()["policy"]["Delegate"] = json!("no");
        }
        if case == "mixed" {
            let mut extra = config["assignments"][0].clone();
            extra["output"] = json!("C");
            config["assignments"].as_array_mut().unwrap().push(extra);
        }
        if case == "unknown" {
            config["assignments"][1]["project"] = json!(fixture.directory.join("missing"));
        }
        let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&config).unwrap()).unwrap();
        let owner = &parsed.assignments()[0];
        let message = json!({"config":config,"shared_group":if case == "wrong-group" {"other"} else {"desk"}});
        let result = epoch.admit(owner, &message, case != "missing-fence");
        if case == "shared" {
            assert!(matches!(
                result.unwrap(),
                Admission::Contained(wlr_content::ProjectKind::Scene)
            ));
        } else {
            assert!(
                !matches!(result, Ok(Admission::Contained(_) | Admission::Web)),
                "{case} must never admit"
            );
            if case != "unknown" {
                let persisted = epoch.status();
                assert_ne!(
                    persisted["coverage"], COVERAGE,
                    "{case} permanently invalidates before launch"
                );
            }
        }
    }
}

/// Decision `shared/epoch-covers-video`: a Video group root is admitted like a Scene one and binds
/// the worker to Video; its worker cannot dispatch another kind.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_video_group_is_contained_and_binds_the_video_dispatch() {
    let fixture = Fixture::new();
    let mut epoch = fixture.initial();
    let mut config = shared_epoch_config(&fixture);
    let source = fixture.directory.join("video");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    fs::write(source.join("clip.mp4"), b"").unwrap();
    for assignment in config["assignments"].as_array_mut().unwrap() {
        assignment["project"] = json!(source);
    }
    let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&config).unwrap()).unwrap();
    let message = json!({"config":config,"shared_group":"desk"});
    assert!(matches!(
        epoch
            .admit(&parsed.assignments()[0], &message, true)
            .unwrap(),
        Admission::Contained(wlr_content::ProjectKind::Video)
    ));
    let persisted = epoch.status();
    assert_eq!(persisted["coverage"], COVERAGE);
    assert!(epoch.execstop_coverage().is_ok());

    let (stream, peer) = UnixStream::pair().unwrap();
    let (control, wire) = crate::manager::WorkerControl::connect(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control
        .set_containment(
            crate::manager::Containment::native(
                false,
                Some(crate::manager::containment::NativeKind::Video),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Video)
            .is_ok()
    );
    for kind in [
        wlr_content::ProjectKind::Scene,
        wlr_content::ProjectKind::Web,
    ] {
        assert!(
            control.validate_project_kind(kind).is_err(),
            "admitted Video cannot authorize {kind:?}"
        );
    }
    drop(peer);
    let _ = wire.join().unwrap();
}

/// Decision `shared/web-groups`: the root of one delegated Web group whose
/// generation holds its own scope is admitted as Web and keeps the epoch's
/// coverage (the coverage line is unchanged); without the held scope, with
/// the wrong group id or without delegation it is never admitted.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_web_group_is_admitted_as_web_and_keeps_coverage() {
    for case in ["web", "unscoped", "wrong-group", "nondelegated"] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        if case == "nondelegated" {
            epoch.owner.as_mut().unwrap()["policy"]["Delegate"] = json!("no");
        }
        let mut config = shared_epoch_config(&fixture);
        let source = fixture.directory.join("web");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("project.json"),
            br#"{"type":"web","file":"index.html"}"#,
        )
        .unwrap();
        fs::write(source.join("index.html"), b"<html></html>").unwrap();
        for assignment in config["assignments"].as_array_mut().unwrap() {
            assignment["project"] = json!(source);
        }
        let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&config).unwrap()).unwrap();
        let group = if case == "wrong-group" {
            "other"
        } else {
            "desk"
        };
        let message = json!({"config":config,"shared_group":group});
        let admission = epoch
            .admit(&parsed.assignments()[0], &message, case != "unscoped")
            .unwrap();
        let persisted = epoch.status();
        if case == "web" {
            assert!(matches!(admission, Admission::Web), "{case}");
            assert_eq!(persisted["coverage"], COVERAGE);
            assert!(epoch.execstop_coverage().is_ok());
        } else {
            assert!(
                !matches!(admission, Admission::Contained(_) | Admission::Web),
                "{case} must never admit"
            );
            assert_ne!(persisted["coverage"], COVERAGE, "{case}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_web_requires_delegated_typed_dispatch_or_invalidates_before_legacy_launch() {
    for delegated in [false, true] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        epoch.owner.as_mut().unwrap()["policy"]["Delegate"] =
            json!(if delegated { "yes" } else { "no" });
        let source = fixture.directory.join("web");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("project.json"),
            br#"{"type":"web","file":"index.html"}"#,
        )
        .unwrap();
        fs::write(source.join("index.html"), b"<html></html>").unwrap();
        let config = json!({"version":11,"assignments":[{"output":"Web","project":source}]});
        let parsed = RuntimeConfig::parse(&serde_json::to_vec(&config).unwrap()).unwrap();
        let admission = epoch
            .admit(&parsed.assignments()[0], &json!({"config":config}), false)
            .unwrap();
        assert_eq!(matches!(admission, Admission::Web), delegated);
        let persisted = epoch.status();
        assert_eq!(persisted["coverage"] == COVERAGE, delegated);
        if !delegated {
            assert!(
                !contained(epoch.admit_class(true, Some(wlr_content::ProjectKind::Scene))),
                "later Scene cannot erase the escaping Web history"
            );
        }
    }
}

#[test]
fn service_epoch_web_actual_kind_guard_cannot_be_downgraded_to_scene_or_video() {
    let (stream, peer) = UnixStream::pair().unwrap();
    let (control, wire) = crate::manager::WorkerControl::connect(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control
        .set_containment(crate::manager::Containment::Web(
            crate::manager::containment::WebContainment::Service,
        ))
        .unwrap();
    assert_eq!(
        control.containment().web(),
        Some(&crate::manager::containment::WebContainment::Service)
    );
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Web)
            .is_ok()
    );
    for kind in [
        wlr_content::ProjectKind::Scene,
        wlr_content::ProjectKind::Video,
    ] {
        assert!(control.validate_project_kind(kind).is_err());
    }
    assert!(
        control
            .set_containment(crate::manager::Containment::native(true, None).unwrap())
            .is_err(),
        "conflicting permissions refuse rather than widening scope"
    );
    for kind in [
        wlr_content::ProjectKind::Scene,
        wlr_content::ProjectKind::Video,
    ] {
        assert!(control.validate_project_kind(kind).is_err());
    }
    drop(peer);
    let _ = wire.join().unwrap();
}

#[test]
fn service_epoch_systemctl_omitted_and_explicit_empty_optional_hooks_are_equivalent() {
    let required = BTreeMap::from([
        ("ExecStart".to_owned(), "/fixture/session serve".to_owned()),
        (
            "ExecStartPost".to_owned(),
            "/fixture/session apply".to_owned(),
        ),
        ("ExecStop".to_owned(), "/fixture/session stop".to_owned()),
        ("KillMode".to_owned(), "control-group".to_owned()),
    ]);
    let mut omitted = required.clone();
    normalize_optional_hooks(&mut omitted).unwrap();
    let mut explicit = required.clone();
    for key in OPTIONAL_HOOKS {
        explicit.insert(key.to_owned(), String::new());
    }
    normalize_optional_hooks(&mut explicit).unwrap();
    assert_eq!(
        omitted, explicit,
        "systemctl omitted hooks canonicalize to the same pinned policy"
    );
    for hook in OPTIONAL_HOOKS {
        let mut configured = required.clone();
        configured.insert(
            hook.to_owned(),
            "{ path=/fixture/hook ; argv[]=/fixture/hook ; ignore_errors=no ; }".into(),
        );
        let before = configured.clone();
        assert!(
            normalize_optional_hooks(&mut configured).is_err(),
            "configured {hook} must refuse"
        );
        assert_eq!(
            configured, before,
            "refusal must not silently erase configured {hook}"
        );
    }
    for required_key in ["ExecStart", "ExecStartPost", "ExecStop", "KillMode"] {
        let mut missing = required.clone();
        missing.remove(required_key);
        normalize_optional_hooks(&mut missing).unwrap();
        assert!(
            !missing.contains_key(required_key),
            "required {required_key} must never be synthesized"
        );
    }
}

// Fedora ships `service.d/10-timeout-abort.conf` for every service; the unit
// was refused for having any drop-in, and the installation failed there.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_admits_drop_ins_and_refuses_what_they_change() {
    let mut unit: BTreeMap<String, String> = [
        ("KillMode", "control-group"),
        ("Restart", "on-failure"),
        ("Type", "notify"),
        (
            "DropInPaths",
            "/usr/lib/systemd/user/service.d/10-timeout-abort.conf",
        ),
    ]
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .into();
    normalize_optional_hooks(&mut unit).unwrap();
    supported_policy(&unit).unwrap();
    for (key, value) in [
        ("KillMode", "process"),
        ("Restart", "always"),
        ("Type", "forking"),
        ("ExecStopPost", "{ path=/fixture/hook ; }"),
    ] {
        let mut changed = unit.clone();
        changed.insert(key.to_owned(), value.to_owned());
        assert!(supported_policy(&changed).is_err(), "{key}={value}");
    }
}

// With both authorities unavailable, the old manager reported the legacy
// fence policy alongside the unsupported service epoch.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_systemctl_unsupported_probe_reason_is_bounded_and_observable() {
    let long_reason = format!("missing service ExecStart: {}", "x".repeat(4096));
    let (epoch, scope) = attested(Err(
        anyhow::anyhow!(long_reason).context("actual current service probe failed")
    ));
    assert!(scope.is_none() && !epoch.attested());
    assert_eq!(epoch.status()["automatic_supported"], false);
    assert_eq!(epoch.status()["coverage"], "unsupported-service");
    let reason = epoch.status()["unsupported_reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(reason.starts_with("actual current service probe failed: missing service ExecStart:"));
    assert!(
        reason.len() == 2048 && reason.ends_with('…'),
        "probe diagnostics use the existing bounded error contract"
    );
    assert!(
        format!("{:#}", epoch.execstop_coverage().unwrap_err()).contains(": unsupported-service: ")
    );
}

/// Decision `groups/service-attestation-by-contract`: the launcher is admitted by ownership and protection, not
/// by its text; a launcher others can modify is refused.
#[test]
fn service_epoch_launcher_requires_protected_owned_file() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new();
    let launcher = fixture.directory.join("launcher");
    fs::write(
        &launcher,
        b"#!/bin/sh\nexec /any/engine manager serve \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    // Any text is acceptable; the system temporary directory is root sticky.
    trusted_launcher(&launcher).unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o720)).unwrap();
    assert!(
        trusted_launcher(&launcher).is_err(),
        "group-writable launcher"
    );
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&fixture.directory, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        trusted_launcher(&launcher).is_err(),
        "launcher directory others can write (substitution)"
    );
    fs::set_permissions(&fixture.directory, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(trusted_launcher(&launcher).is_err(), "not executable");
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    // A link to a launcher in a writable place resolves to an unprotected file.
    let writable = fixture.directory.join("drop");
    fs::create_dir(&writable).unwrap();
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o777)).unwrap();
    let planted = writable.join("launcher");
    fs::copy(&launcher, &planted).unwrap();
    fs::set_permissions(&planted, fs::Permissions::from_mode(0o700)).unwrap();
    let link = fixture.directory.join("linked");
    symlink(&planted, &link).unwrap();
    assert!(
        trusted_launcher(&link).is_err(),
        "link into a writable directory"
    );
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o700)).unwrap();
}

/// Startup replays only A once from per-output desired state with A and B assigned.
/// The topology plan's Shared process bootstraps only the enabled output.
#[cfg(target_os = "linux")]
#[test]
fn saved_enabled_subset_of_a_group_projects_only_its_members() {
    let fixture = Fixture::new();
    let plan_document = shared_epoch_config(&fixture);
    let mut desired = plan_document.clone();
    desired.as_object_mut().unwrap().remove("groups");
    let mut saved = fixture.clean.clone();
    saved["desired"] = desired.clone();
    saved["enabled"] = json!(["A"]);
    let StartupApply::Subset(enabled) = saved_intent_decision(Some(&saved), &desired) else {
        panic!("the enabled subset of a group starts");
    };
    assert_eq!(enabled, BTreeSet::from(["A".to_owned()]));
    // Groups are the topology plan's, built the way the plan builds them.
    let shared = Config::parse_shared_v2(&serde_json::to_vec(&plan_document).unwrap()).unwrap();
    let plan = shared.plan().unwrap();
    let root = Ticket {
        request: 90,
        connection: 1,
    };
    let selected = crate::manager_runtime::group_runtime::project_enabled_specification(
        shared.specifications().pop().unwrap(),
        &enabled,
    )
    .unwrap();
    assert_eq!(selected.members.len(), 1);
    assert_eq!(selected.members[0].output, "A");
    assert_eq!(
        shared.assignments().len(),
        2,
        "projection does not narrow public and durable desired state"
    );
    let entries = json!(selected.members.iter().enumerate().map(|(index, member)| json!({"output":member.output,"request":root.request+1+index as u64,"connection":root.connection})).collect::<Vec<_>>());
    let projected = crate::manager_runtime::project_group_bootstrap(
        &plan.groups[0],
        &entries,
        root,
        &json!(true),
    )
    .unwrap();
    assert_eq!(projected.len(), 1);
    assert_eq!(projected[0].0.output, "A");
    let (sender, _received) = crate::manager::WorkerEvents::channel(32).unwrap();
    let control = crate::manager_runtime::group_runtime::Control::new(
        root,
        projected,
        sender,
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    assert_eq!(
        control
            .views()
            .iter()
            .map(|view| view.name.as_str())
            .collect::<Vec<_>>(),
        ["A"]
    );
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(
        control
            .set_desktop_pause(
                2,
                json!({"A":{"paused":false,"cap":null},"B":{"paused":false,"cap":null}})
                    .as_object()
                    .unwrap()
            )
            .is_err(),
        "disabled output cannot return through desktop notifications"
    );
    for bad in [
        json!([]),
        json!([{"output":"A-extra","request":91,"connection":1}]),
        json!([{"output":"unknown","request":91,"connection":1}]),
        json!([{"output":"A","request":90,"connection":1}]),
        json!([{"output":"A","request":91,"connection":1,"extra":true}]),
        json!([{"output":"A","request":"91","connection":1}]),
        json!([{"output":"A","request":91,"connection":1},{"output":"A","request":92,"connection":1}]),
    ] {
        assert!(
            crate::manager_runtime::project_group_bootstrap(
                &plan.groups[0],
                &bad,
                root,
                &json!(true)
            )
            .is_err(),
            "{bad}"
        );
    }
    assert!(
        crate::manager_runtime::project_group_bootstrap(
            &plan.groups[0],
            &entries,
            root,
            &json!(false)
        )
        .is_err(),
        "singleton cannot use the ordinary full bootstrap"
    );
    assert!(
        crate::manager_runtime::project_group_bootstrap(
            &plan.groups[0],
            &entries,
            root,
            &json!("true")
        )
        .is_err(),
        "malformed private marker refuses"
    );
    let wrong_order = json!([{"output":"B","request":92,"connection":1},{"output":"A","request":91,"connection":1}]);
    assert!(
        crate::manager_runtime::project_group_bootstrap(
            &plan.groups[0],
            &wrong_order,
            root,
            &json!(false)
        )
        .is_err()
    );
}

/// Decision `manager/startup-replay-skips-user-stopped`: a startup replay on a clean start against this boot's Store.
#[test]
fn clean_startup_replay_keeps_saved_stops_of_an_unchanged_desired_state() {
    let fixture = Fixture::new();
    let decide =
        |saved: &Value, requested: &Value| match saved_intent_decision(Some(saved), requested) {
            StartupApply::Ordinary => "ordinary".to_owned(),
            StartupApply::Hold => "hold".to_owned(),
            StartupApply::Subset(enabled) => enabled.into_iter().collect::<Vec<_>>().join(","),
        };
    let desired = fixture.clean["desired"].clone();
    assert!(matches!(
        saved_intent_decision(None, &desired),
        StartupApply::Ordinary
    ));
    assert_eq!(decide(&fixture.clean, &desired), "ordinary");
    let mut stopped = fixture.clean.clone();
    stopped["enabled"] = json!(["Scene-B"]);
    assert_eq!(decide(&stopped, &desired), "Scene-B");
    stopped["enabled"] = json!([]);
    assert_eq!(decide(&stopped, &desired), "hold");
    let mut changed = desired.clone();
    changed["assignments"][0]["fps"] = json!(12);
    assert_eq!(
        decide(&stopped, &changed),
        "ordinary",
        "edited file is intent"
    );
    let mut invalid = stopped.clone();
    invalid["enabled"] = json!(["unknown"]);
    assert_eq!(decide(&invalid, &desired), "ordinary");
    invalid["enabled"] = json!("Scene-B");
    assert_eq!(decide(&invalid, &desired), "ordinary");
    // Only per-output assignments are stored for outputs that share a process.
    let mut shared = shared_epoch_config(&fixture);
    shared.as_object_mut().unwrap().remove("groups");
    let mut saved = fixture.clean.clone();
    saved["desired"] = shared.clone();
    saved["enabled"] = json!(["B"]);
    assert_eq!(decide(&saved, &shared), "B");
    saved["enabled"] = json!([]);
    assert_eq!(decide(&saved, &shared), "hold");
    saved["enabled"] = json!(["A", "B"]);
    assert_eq!(decide(&saved, &shared), "ordinary");
}

/// Decision `manager/service-contract-no-execstartpost`: the manager restores its own intent at serve, so the unit
/// has no ExecStartPost; any command there, even this launcher's former
/// `apply`, is not the supported contract.
#[test]
fn service_epoch_start_post_must_be_absent() {
    let launcher = "/home/user/.local/bin/wallarium-session";
    let command = |path: &str, action: &str| {
        format!(
            "{{ path={path} ; argv[]={path} {action} ; ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }}"
        )
    };
    assert_eq!(
        start_post_policy(None).as_deref(),
        Some(""),
        "unit without ExecStartPost (systemctl omits it)"
    );
    assert_eq!(start_post_policy(Some("")).as_deref(), Some(""));
    for (case, value) in [
        ("former launcher apply", command(launcher, "apply")),
        ("foreign program", command("/tmp/evil", "apply")),
        ("own launcher, other action", command(launcher, "serve")),
        (
            "ignored failure",
            command(launcher, "apply").replace("ignore_errors=no", "ignore_errors=yes"),
        ),
    ] {
        assert!(start_post_policy(Some(&value)).is_none(), "{case}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn start_after_logout_seeds_intent() {
    let fixture = Fixture::new();
    let intent_dir = fixture.directory.join("intent");
    let mut saved_intent = intent::IntentStore::open(&intent_dir).unwrap();
    let enabled = BTreeSet::from(["Scene-A".to_owned(), "Scene-B".to_owned()]);
    saved_intent
        .record(intent::Intent {
            desired: fixture.clean["desired"].clone(),
            enabled: enabled.clone(),
            wallpapers: crate::config::Wallpapers::default(),
        })
        .unwrap();
    drop(saved_intent);

    let directory = fixture.directory.join("runtime-store");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let store = Store::open(&directory).unwrap();
    store.prepare_boot_store().unwrap();
    assert!(store.read().unwrap().is_none());

    let saved_intent = intent::IntentStore::open(&intent_dir).unwrap();
    assert!(intent::seed_boot_store(&store, saved_intent.intent()).unwrap());
    let (document, seed) = parse_boot_state(&store.read().unwrap().unwrap()).unwrap();
    assert_eq!(document["desired"], saved_intent.intent().desired);
    assert_eq!(seed.revision, 0);
    assert!(!seed.runtime_active);
    write_ample_memory(&fixture.directory);
    let mut server =
        Server::restore(store, &directory, crate::desktop_id::DesktopId::for_test(1)).unwrap();
    server.memory_roots = memory_roots(&fixture.directory);
    assert_eq!(server.revision, seed.revision);
    assert_eq!(server.enabled, enabled);
    for assignment in seed.desired.assignments {
        let output = &assignment.output;
        assert_eq!(
            server.desired[output].value().unwrap(),
            assignment.value().unwrap()
        );
        assert!(server.state.outputs[output].last_failure.is_none());
        assert!(server.recovery_requirement(output).is_none());
    }
    assert!(!server.saved_runtime_active);
    assert!(server.previous.is_none());
}

/// Decision `packaging/dead-epoch-file-change-not-recovery`: the Shared ExecStop client is the protected engine file the
/// launcher names, even after an upgrade renamed a new engine over the one
/// the manager runs; the command stays exact.
#[test]
fn service_epoch_execstop_client_is_the_trusted_engine_the_launcher_names() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let uid = rustix::process::geteuid().as_raw();
    let bin = fixture.directory.join("bin");
    fs::create_dir(&bin).unwrap();
    let engine = bin.join("wallarium");
    let install = |text: &[u8]| {
        let next = bin.join(".wallarium.new");
        fs::write(&next, text).unwrap();
        fs::set_permissions(&next, fs::Permissions::from_mode(0o755)).unwrap();
        fs::rename(&next, &engine).unwrap();
    };
    install(b"release A");
    let launcher = fixture.directory.join("wallarium-session");
    let text = format!(
        "#!/bin/sh\nengine='{}'\ncase \"$1\" in stop) exec \"$engine\" manager quiesce ;; esac\n",
        engine.display()
    );
    let state = "/state/dir";
    let path = engine.to_str().unwrap().as_bytes().to_vec();
    let args = |argv0: &[u8]| -> Vec<Vec<u8>> {
        vec![
            argv0.to_vec(),
            b"manager".to_vec(),
            b"quiesce".to_vec(),
            b"--state-dir".to_vec(),
            state.as_bytes().to_vec(),
        ]
    };
    let check = |argv: &[Vec<u8>], client: &fs::Metadata, text: &str| {
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        quiesce_client(&launcher, text, state, &argv, client, uid)
    };
    let release_a = fs::metadata(&engine).unwrap();
    check(&args(&path), &release_a, &text).unwrap();
    // The upgrade: a new inode at the same path. The manager still runs A.
    install(b"release B");
    let release_b = fs::metadata(&engine).unwrap();
    assert_ne!(release_a.ino(), release_b.ino());
    check(&args(&path), &release_b, &text).unwrap();
    let refused = |argv: &[Vec<u8>], client: &fs::Metadata, text: &str, why: &str| {
        let error = check(argv, client, text).expect_err(why);
        format!("{error:#}")
    };
    // The client executes a file other than the one its path names now.
    assert!(
        refused(&args(&path), &release_a, &text, "stale inode")
            .contains("does not execute the file its path names")
    );
    // A path the launcher does not name, also as a mere prefix of one.
    let other = bin.join("wallpaper");
    fs::copy(&engine, &other).unwrap();
    let other_path = other.to_str().unwrap().as_bytes().to_vec();
    assert!(
        refused(
            &args(&other_path),
            &fs::metadata(&other).unwrap(),
            &text,
            "unnamed"
        )
        .contains("not the engine the service launcher names")
    );
    // Relative or non-normal paths.
    assert!(
        refused(&args(b"wallarium"), &release_b, &text, "relative")
            .contains("not absolute and normal")
    );
    let dotted = format!("{}/../bin/wallarium", bin.display());
    assert!(
        refused(&args(dotted.as_bytes()), &release_b, &text, "dot-dot")
            .contains("not absolute and normal")
    );
    // Not the exact quiesce command.
    let mut wrong = args(&path);
    wrong[4] = b"/another/state".to_vec();
    assert!(
        refused(&wrong, &release_b, &text, "state dir").contains("exact supported quiesce command")
    );
    // A group-writable engine, or a directory others can write: untrusted.
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(
        refused(&args(&path), &release_b, &text, "group-writable").contains("not a protected file")
    );
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        refused(&args(&path), &release_b, &text, "writable directory")
            .contains("not a protected file")
    );
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    check(&args(&path), &release_b, &text).unwrap();
    // Decision `packaging/shared-execstop-unit-attestation`: the launcher itself changed (a new release directory).
    // The client is checked against the launcher text on disk at stop, not
    // the text the epoch saw at start: the new engine it names is accepted,
    // the old path it no longer names is not.
    let next = fixture.directory.join("next");
    fs::create_dir(&next).unwrap();
    let moved = next.join("wallarium");
    fs::copy(&engine, &moved).unwrap();
    let moved_path = moved.to_str().unwrap().as_bytes().to_vec();
    let new_text = format!(
        "#!/bin/sh\n# release C\nexec '{}' manager \"$@\"\n",
        moved.display()
    );
    check(
        &args(&moved_path),
        &fs::metadata(&moved).unwrap(),
        &new_text,
    )
    .unwrap();
    assert!(
        refused(
            &args(&path),
            &release_b,
            &new_text,
            "path of the old launcher"
        )
        .contains("not the engine the service launcher names")
    );
}

/// Decision `packaging/shared-execstop-unit-attestation`: launcher and unit bytes are diagnostics at ExecStop. The
/// drift names what changed and NeedDaemonReload (systemd then still runs the
/// loaded old definition, which the stop is attested against).
#[test]
fn service_epoch_execstop_installed_drift_is_diagnostic_and_names_need_daemon_reload() {
    let installed = json!({"engine":[1,2,3,4,5],"launcher_bytes":"L","fragment_bytes":"U"});
    assert_eq!(
        installed_drift(&installed, "L", Some("U"), Some("no")),
        None
    );
    let launcher = installed_drift(&installed, "L2", Some("U"), Some("no")).unwrap();
    assert!(launcher.contains("(launcher text)") && launcher.contains("NeedDaemonReload=no"));
    let pending = installed_drift(&installed, "L", Some("U2"), Some("yes")).unwrap();
    assert!(pending.contains("(unit file)") && pending.contains("NeedDaemonReload=yes"));
    let reload_only = installed_drift(&installed, "L", Some("U"), Some("yes")).unwrap();
    assert!(reload_only.contains("(none)"), "{reload_only}");
    let unreadable = installed_drift(&installed, "L", None, None).unwrap();
    assert!(unreadable.contains("unit file") && unreadable.contains("NeedDaemonReload=unknown"));
}

#[test]
fn service_epoch_launcher_names_whole_paths_only() {
    let text = "engine='/opt/wallarium/bin/wallarium'\nexec \"$engine\" manager serve\n";
    assert!(launcher_names(text, "/opt/wallarium/bin/wallarium"));
    assert!(launcher_names("exec /opt/e manager", "/opt/e"));
    assert!(launcher_names("engine=/opt/e", "/opt/e"));
    assert!(!launcher_names(text, "/opt/wallarium/bin/wallpaper"));
    assert!(!launcher_names(text, "/wallarium/bin/wallarium"));
    assert!(!launcher_names(text, ""));
}

/// Decision `shared/group-candidate-generation-scope`: the make-before-break candidate of a group is
/// admitted like its running generation (same group, its own request) and
/// the epoch keeps covering the service; the service census walks both
/// nested generation scopes.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_two_generations_of_one_group_stay_covered_and_censused() {
    let fixture = Fixture::new();
    let mut epoch = fixture.initial();
    let config = shared_epoch_config(&fixture);
    let parsed = RuntimeConfig::parse_plan(&serde_json::to_vec(&config).unwrap()).unwrap();
    for request in [900, 901] {
        let message = json!({"config":config,"shared_group":"desk","request":request});
        assert!(matches!(
            epoch
                .admit(&parsed.assignments()[0], &message, true)
                .unwrap(),
            Admission::Contained(wlr_content::ProjectKind::Scene)
        ));
    }
    let persisted = epoch.status();
    assert_eq!(persisted["coverage"], COVERAGE);
    assert!(epoch.execstop_coverage().is_ok());

    // Service scope with the manager subgroup and two generation scopes.
    let service = fixture.directory.join("service-scope");
    let pid = std::process::id();
    for (group, procs) in [
        ("", String::new()),
        ("manager", String::new()),
        ("worker-900-a", String::new()),
        ("worker-901-b", format!("{pid}\n")),
    ] {
        let path = service.join(group);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("cgroup.type"), "domain\n").unwrap();
        fs::write(path.join("cgroup.procs"), procs).unwrap();
    }
    let held =
        cgroup::Group::fixture(File::open(&fixture.directory).unwrap(), "service-scope").unwrap();
    let members = held.processes(256, 512).unwrap();
    assert!(
        members.contains(&pid),
        "a process in the candidate's scope is a service member"
    );
}
