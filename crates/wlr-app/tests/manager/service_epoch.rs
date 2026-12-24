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
    fn current(&self, pid: u32) -> Current {
        Current::synthetic(&self.store, &self.directory, pid)
    }
    #[cfg(target_os = "linux")]
    fn initial(&self) -> Epoch {
        bootstrap_with(&self.store, &self.directory, |prior| {
            assert!(prior.is_none());
            Ok(self.current(100))
        })
        .unwrap()
    }
    #[cfg(target_os = "linux")]
    fn dirty(&self) -> Value {
        let mut next = self.clean.clone();
        next["runtime_active"] = json!(true);
        next["revision"] = json!(15);
        next
    }
    #[cfg(target_os = "linux")]
    fn save(&self, doc: &Value) {
        assert!(matches!(
            self.store
                .replace(&serde_json::to_vec(doc).unwrap())
                .unwrap(),
            Durability::Durable
        ));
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
#[test]
fn service_epoch_next_supported_start_recovers_full_envelope_without_manual_proof() {
    let fixture = Fixture::new();
    let mut old = fixture.initial();
    assert!(old.status()["automatic_supported"].as_bool().unwrap());
    let dirty = fixture.dirty();
    old.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    drop(old); // Model process death after the dirty marker, before retirement.
    let mut calls = 0;
    let recovered = bootstrap_with(&fixture.store, &fixture.directory, |prior| {
        assert_eq!(prior, Some(100));
        calls += 1;
        let mut current = fixture.current(200);
        // Only the fresh systemd apply helper and its current descendants may
        // accompany the new manager. These are synthetic identities, not proof.
        current.unit.insert("ControlPID".into(), "201".into());
        current.members.insert(201, (50, 201));
        current.members.insert(202, (201, 202));
        Ok(current)
    })
    .unwrap();
    assert_eq!(
        calls, 2,
        "live identity/scope must be refreshed before replacing Store"
    );
    let mut expected = dirty;
    expected["runtime_active"] = json!(false);
    expected["revision"] = json!(16);
    assert_eq!(
        fixture.document(),
        expected,
        "desired/confirmed/previous/enabled/audio/workers/failures stay exact"
    );
    assert_eq!(recovered.record["owner"]["manager"]["pid"], 200);
    assert_eq!(recovered.status()["previous_scope_extinct"], true);
    assert!(
        recovered.status()["previous_clean_ack"].is_null(),
        "scope extinction never invents the lost cleanup ACK"
    );
    assert!(fixture.store.read_service_epoch().unwrap().is_some());
}

// Without the change an unfenced manager reports the legacy policy even
// when service-epoch recovery succeeds under the attested unit contract.
#[cfg(target_os = "linux")]
#[test]
fn undelegated_service_recovers_dirty_store_with_a_proven_extinct_prior_epoch() {
    let fixture = Fixture::new();
    let mut old = Epoch::test_undelegated_bootstrap(&fixture.store, &fixture.directory).unwrap();
    assert!(!old.delegated());
    assert_eq!(old.status()["automatic_supported"], true);
    let dirty = fixture.dirty();
    old.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);

    let mut calls = 0;
    let recovered = bootstrap_with(&fixture.store, &fixture.directory, |prior| {
        assert_eq!(prior, Some(100));
        calls += 1;
        Ok(Current::synthetic_undelegated(
            &fixture.store,
            &fixture.directory,
            200,
        ))
    })
    .unwrap();
    assert_eq!(calls, 2);
    assert!(!recovered.delegated());
    assert!(recovered.recovered_previous());
    let mut expected = dirty;
    expected["runtime_active"] = json!(false);
    expected["revision"] = json!(16);
    assert_eq!(fixture.document(), expected);
    let fence = crate::manager_runtime::owned_scope::Recovery::default();
    assert_eq!(fence.status()["policy"], "unsupported");

    // Recovery left an exact startup replay checkpoint, even though the
    // runtime marker is clean. Losing attestation still refuses startup.
    let store_before = fixture.store.read().unwrap();
    let epoch_before = fixture.store.read_service_epoch().unwrap();
    let error = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        bail!("lost service attestation")
    })
    .err()
    .unwrap();
    assert!(format!("{error:#}").contains("requires supported current-service authority"));
    assert_eq!(fixture.store.read().unwrap(), store_before);
    assert_eq!(fixture.store.read_service_epoch().unwrap(), epoch_before);
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_adjacent_store_values_cover_both_atomic_crash_windows() {
    for commit in [false, true] {
        let fixture = Fixture::new();
        let mut old = fixture.initial();
        let dirty = fixture.dirty();
        old.prepare_store(&fixture.store, &dirty).unwrap();
        assert!(matches_store(&old.record, &fixture.clean));
        assert!(matches_store(&old.record, &dirty));
        if commit {
            fixture.save(&dirty);
        }
        drop(old);
        let next = bootstrap_with(&fixture.store, &fixture.directory, |_| {
            Ok(fixture.current(200))
        })
        .unwrap();
        assert_eq!(next.status()["previous_scope_extinct"], commit);
        assert_eq!(fixture.document()["runtime_active"], false);
        assert_eq!(fixture.document()["revision"], if commit { 16 } else { 14 });
    }
    // A later Store update that never committed still covers its preceding dirty
    // value. Replaying a non-adjacent or manually edited document is refused.
    let fixture = Fixture::new();
    let mut old = fixture.initial();
    let dirty = fixture.dirty();
    old.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    let mut next = dirty.clone();
    next["revision"] = json!(16);
    next["failures"] = json!({});
    old.prepare_store(&fixture.store, &next).unwrap();
    drop(old);
    bootstrap_with(&fixture.store, &fixture.directory, |_| {
        Ok(fixture.current(200))
    })
    .unwrap();
    assert_eq!(fixture.document()["failures"], dirty["failures"]);
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_missing_changed_unconfirmed_or_populated_authority_never_mutates_store() {
    for case in [
        "missing",
        "malformed",
        "other-version",
        "unsupported-current-service",
        "unsupported",
        "missing-owner-field",
        "wrong-boot",
        "same-invocation",
        "host-reused",
        "manager-live-or-reused",
        "changed-config",
        "store-lock-changed",
        "extra-old-member",
        "extra-new-member",
        "new-manager-missing",
        "old-group-missing",
        "changed-second-observation",
        "document-mismatch",
    ] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        let dirty = fixture.dirty();
        epoch.prepare_store(&fixture.store, &dirty).unwrap();
        fixture.save(&dirty);
        let mut record = epoch.record;
        match case {
            "other-version" => record["version"] = json!(SCHEMA + 1),
            "unsupported" => record["coverage"] = json!("unsupported-backend-or-shared"),
            "missing-owner-field" => {
                record["owner"].as_object_mut().unwrap().remove("host");
            }
            "wrong-boot" => record["owner"]["boot"] = json!("another-boot"),
            "same-invocation" => record["owner"]["invocation"] = json!(format!("{:032x}", 200)),
            "host-reused" => record["owner"]["host"]["starttime"] = json!(49),
            // An installed file changing is an update (decision `packaging/dead-epoch-file-change-not-recovery`); a
            // different unit policy is still a different service.
            "changed-config" => record["owner"]["policy"]["Restart"] = json!("on-failure"),
            "store-lock-changed" => record["owner"]["store"] = json!([7, 7, 7, 7]),
            "document-mismatch" => record["stores"] = json!([fixture.clean]),
            "old-group-missing" => {
                record["owner"].as_object_mut().unwrap().remove("group");
            }
            _ => {}
        }
        fixture
            .store
            .replace_service_epoch(&serde_json::to_vec(&record).unwrap())
            .unwrap();
        if case == "missing" {
            fs::remove_file(fixture.directory.join("service-epoch.json")).unwrap();
        }
        if case == "malformed" {
            fixture.store.replace_service_epoch(b"{").unwrap();
        }
        let before = fixture.store.read().unwrap().unwrap();
        let epoch_before = fixture.store.read_service_epoch().unwrap();
        let mut calls = 0;
        let result = bootstrap_with(&fixture.store, &fixture.directory, |_| {
            if case == "unsupported-current-service" {
                bail!("unconfirmed service authority");
            }
            calls += 1;
            let mut current = fixture.current(200);
            match case {
                "manager-live-or-reused" => current.prior_pid_absent = false,
                "extra-old-member" => {
                    current.members.insert(101, (100, 101));
                }
                "extra-new-member" => {
                    current.members.insert(201, (200, 201));
                }
                "new-manager-missing" => {
                    current.members.remove(&200);
                }
                "changed-second-observation" if calls == 2 => {
                    current.owner["invocation"] = json!(format!("{:032x}", 201))
                }
                _ => {}
            }
            Ok(current)
        });
        let error = result
            .err()
            .unwrap_or_else(|| panic!("{case}: recovery must refuse"));
        assert_eq!(fixture.store.read().unwrap().unwrap(), before, "{case}");
        let suffix = match case {
            "malformed" => Some("unknown".to_owned()),
            "other-version" => Some((SCHEMA + 1).to_string()),
            _ => None,
        };
        if let Some(suffix) = suffix {
            assert!(
                format!("{error:#}").contains("no durable service epoch"),
                "{error:#}"
            );
            assert_eq!(fixture.store.read_service_epoch().unwrap(), None);
            assert_eq!(
                fs::read(
                    fixture
                        .directory
                        .join(format!("service-epoch.json.old-v{suffix}"))
                )
                .unwrap(),
                epoch_before.unwrap(),
                "{case}: the original epoch is set aside"
            );
        } else {
            assert_eq!(
                fixture.store.read_service_epoch().unwrap(),
                epoch_before,
                "{case}: refusal preserves evidence"
            );
        }
    }
}

#[cfg(target_os = "linux")]
fn contained(admission: Admission) -> bool {
    matches!(admission, Admission::Contained(_))
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_unsupported_admission_is_durably_invalidated_before_launch_and_never_reenabled() {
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
                    .admit_class(&fixture.store, true, Some(admitted))
                    .unwrap(),
                Admission::Contained(kind) if kind == admitted
            ));
        }
        assert!(epoch.execstop_coverage().is_ok());
        assert!(!contained(
            epoch
                .admit_class(&fixture.store, independent, kind)
                .unwrap()
        ));
        let persisted: Value =
            serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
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
            epoch
                .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Scene))
                .unwrap()
        ));
        assert_eq!(fixture.document(), fixture.clean);
    }
    let fixture = Fixture::new();
    let mut epoch = fixture.initial();
    let before = fixture.store.read().unwrap().unwrap();
    fixture.store.fail_next_directory_sync();
    assert!(
        epoch
            .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Web))
            .is_err()
    );
    assert!(
        epoch
            .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Scene))
            .is_err()
    );
    assert!(
        epoch
            .prepare_store(&fixture.store, &fixture.dirty())
            .is_err()
    );
    assert_eq!(fixture.store.read().unwrap().unwrap(), before);
    assert_eq!(epoch.status()["durability_unknown"], true);
    assert!(
        format!("{:#}", epoch.execstop_coverage().unwrap_err())
            .contains(": service-epoch-durability-unknown: ")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_metadata_publication_failure_cannot_publish_new_intent() {
    let fixture = Fixture::new();
    let mut epoch = fixture.initial();
    let before = fixture.store.read().unwrap().unwrap();
    fixture.store.fail_next_directory_sync();
    assert!(
        epoch
            .prepare_store(&fixture.store, &fixture.dirty())
            .is_err()
    );
    assert_eq!(fixture.store.read().unwrap().unwrap(), before);
    assert!(
        epoch
            .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Scene))
            .is_err()
    );
    // Unsupported clean startup must replace a stale eligible epoch, even if
    // the next requested project happens to be Scene.
    let mut unsupported = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        bail!("not supported user service")
    })
    .unwrap();
    assert!(!contained(
        unsupported
            .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Scene))
            .unwrap()
    ));
    assert_eq!(unsupported.status()["automatic_supported"], false);
    assert!(
        format!("{:#}", unsupported.execstop_coverage().unwrap_err())
            .contains(": unsupported-service: ")
    );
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
            epoch.record["owner"]["policy"]["Delegate"] = json!("no");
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
        let result = epoch.admit(&fixture.store, owner, &message, case != "missing-fence");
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
                let persisted: Value =
                    serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap())
                        .unwrap();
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
            .admit(&fixture.store, &parsed.assignments()[0], &message, true)
            .unwrap(),
        Admission::Contained(wlr_content::ProjectKind::Video)
    ));
    let persisted: Value =
        serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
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
            epoch.record["owner"]["policy"]["Delegate"] = json!("no");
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
            .admit(
                &fixture.store,
                &parsed.assignments()[0],
                &message,
                case != "unscoped",
            )
            .unwrap();
        let persisted: Value =
            serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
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
fn service_epoch_shared_dirty_retains_full_envelope_and_partial_stop_intent() {
    for enabled in [json!(["A", "B"]), json!(["A"]), json!([])] {
        let fixture = Fixture::new();
        let mut desired = shared_epoch_config(&fixture);
        desired.as_object_mut().unwrap().remove("groups");
        let mut old = fixture.initial();
        let mut dirty = fixture.dirty();
        dirty["desired"] = desired.clone();
        dirty["enabled"] = enabled;
        old.prepare_store(&fixture.store, &dirty).unwrap();
        fixture.save(&dirty);
        let recovered = bootstrap_with(&fixture.store, &fixture.directory, |_| {
            Ok(fixture.current(200))
        })
        .unwrap();
        let mut expected = dirty.clone();
        expected["runtime_active"] = json!(false);
        expected["revision"] = json!(16);
        assert_eq!(fixture.document(), expected);
        assert!(recovered.recovered_previous());
        assert_eq!(
            matches!(
                startup_decision(&expected, &desired, StartupOrigin::Recovered),
                StartupApply::Ordinary
            ),
            dirty["enabled"] == json!(["A", "B"])
        );
        assert!(
            matches!(
                startup_decision(
                    &expected,
                    &fixture.clean["desired"],
                    StartupOrigin::Recovered
                ),
                StartupApply::Hold
            ),
            "stale disk config cannot overwrite saved intent"
        );
        assert_eq!(recovered.status()["previous_clean_ack"], Value::Null);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_older_coverage_and_same_kernel_scope_never_retire_dirty_store() {
    for case in [
        "old-schema",
        "old-coverage",
        "same-kernel-scope",
        "same-owner",
    ] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        let dirty = fixture.dirty();
        epoch.prepare_store(&fixture.store, &dirty).unwrap();
        fixture.save(&dirty);
        match case {
            "old-schema" => epoch.record["version"] = json!(1),
            "old-coverage" => epoch.record["coverage"] = json!("actual-scene-service-contained-v1"),
            "same-kernel-scope" => {
                epoch.record["owner"]["group"] = fixture.current(200).owner["group"].clone()
            }
            "same-owner" => epoch.record["owner"] = fixture.current(200).owner,
            _ => unreachable!(),
        }
        fixture
            .store
            .replace_service_epoch(&serde_json::to_vec(&epoch.record).unwrap())
            .unwrap();
        let before = fixture.store.read().unwrap();
        assert!(
            bootstrap_with(&fixture.store, &fixture.directory, |_| Ok(
                fixture.current(200)
            ))
            .is_err(),
            "{case}"
        );
        assert_eq!(fixture.store.read().unwrap(), before, "{case}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn service_epoch_web_requires_delegated_typed_dispatch_or_invalidates_before_legacy_launch() {
    for delegated in [false, true] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        epoch.record["owner"]["policy"]["Delegate"] = json!(if delegated { "yes" } else { "no" });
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
            .admit(
                &fixture.store,
                &parsed.assignments()[0],
                &json!({"config":config}),
                false,
            )
            .unwrap();
        assert_eq!(matches!(admission, Admission::Web), delegated);
        let persisted: Value =
            serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
        assert_eq!(persisted["coverage"] == COVERAGE, delegated);
        if !delegated {
            assert!(
                !contained(
                    epoch
                        .admit_class(&fixture.store, true, Some(wlr_content::ProjectKind::Scene))
                        .unwrap()
                ),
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

/// The service crashed before an update that changed how its unit reports the
/// start: the wallpapers come back all the same.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_survives_another_type_of_the_unit() {
    let fixture = Fixture::new();
    let mut epoch = fixture.initial();
    let dirty = fixture.dirty();
    epoch.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    let mut record = epoch.record;
    record["owner"]["policy"]["Type"] = json!("exec");
    fixture
        .store
        .replace_service_epoch(&serde_json::to_vec(&record).unwrap())
        .unwrap();
    let next = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        let mut current = fixture.current(200);
        current.owner["policy"]["Type"] = json!("notify");
        Ok(current)
    })
    .unwrap();
    assert_eq!(next.status()["previous_scope_extinct"], true);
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

// The old dirty-start error omitted the recovery hint for this failed probe.
// On a clean start the same probe must still write an unsupported epoch.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_failed_probe_adds_recovery_hint_only_for_dirty_start() {
    let fixture = Fixture::new();
    let probe = |_| -> Result<Current> { bail!("current-service probe failed") };
    bootstrap_with(&fixture.store, &fixture.directory, probe).unwrap();
    let saved: Value =
        serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
    assert_eq!(saved["coverage"], "unsupported-service");
    assert_eq!(saved["unsupported_reason"], "current-service probe failed");

    fixture.store.fail_next_directory_sync();
    let error = bootstrap_with(&fixture.store, &fixture.directory, probe)
        .err()
        .unwrap();
    let message = format!("{error:#}");
    let store_path = fixture.directory.join(BOOT_STORE_FILE);
    assert!(
        message.contains("service epoch durability is unconfirmed"),
        "{message}"
    );
    assert!(!message.contains("reboot"), "{message}");
    assert!(
        !message.contains(store_path.to_string_lossy().as_ref()),
        "{message}"
    );

    fixture.save(&fixture.dirty());
    let error = bootstrap_with(&fixture.store, &fixture.directory, probe)
        .err()
        .unwrap();
    let message = format!("{error:#}");
    assert!(message.contains("reboot"), "{message}");
    assert!(
        message.contains(store_path.to_string_lossy().as_ref()),
        "{message}"
    );
}

// With both authorities unavailable, the old manager reported the legacy
// fence policy alongside the unsupported service epoch.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_systemctl_unsupported_probe_reason_is_bounded_durable_and_observable() {
    let fixture = Fixture::new();
    let long_reason = format!("missing service ExecStart: {}", "x".repeat(4096));
    let epoch = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        Err(anyhow::anyhow!(long_reason.clone()).context("actual current service probe failed"))
    })
    .unwrap();
    assert_eq!(epoch.status()["automatic_supported"], false);
    let fence = crate::manager_runtime::owned_scope::Recovery::default();
    assert_eq!(fence.status()["policy"], "unsupported");
    let reason = epoch.status()["unsupported_reason"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(reason.starts_with("actual current service probe failed: missing service ExecStart:"));
    assert!(
        reason.len() == 2048 && reason.ends_with('…'),
        "probe diagnostics use the existing bounded error contract"
    );
    let saved: Value =
        serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
    assert_eq!(saved["unsupported_reason"], reason);
    assert_eq!(saved["coverage"], "unsupported-service");
    assert!(saved["owner"].is_null());
    assert_eq!(
        fixture.document(),
        fixture.clean,
        "probe diagnostics do not rewrite desired intent"
    );
    // A clean unsupported start must not leave evidence authorizing the
    // following dirty start, even when that start can attest its own unit.
    let dirty = fixture.dirty();
    fixture.save(&dirty);
    let store_before = fixture.store.read().unwrap();
    let epoch_before = fixture.store.read_service_epoch().unwrap();
    for probe_succeeds in [false, true] {
        let refused = bootstrap_with(&fixture.store, &fixture.directory, |_| {
            if probe_succeeds {
                Ok(fixture.current(100))
            } else {
                bail!("current-service probe failed again");
            }
        });
        assert!(refused.is_err());
        assert_eq!(fixture.store.read().unwrap(), store_before);
        assert_eq!(fixture.store.read_service_epoch().unwrap(), epoch_before);
    }
    fixture.save(&fixture.clean);
    let supported = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        Ok(fixture.current(100))
    })
    .unwrap();
    assert!(
        supported.status()["unsupported_reason"].is_null(),
        "qualified current service has no stale blocker"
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
fn service_epoch_mixed_enabled_replay_is_exact_once_and_projects_only_surviving_tickets() {
    let fixture = Fixture::new();
    let plan_document = shared_epoch_config(&fixture);
    let mut desired = plan_document.clone();
    desired.as_object_mut().unwrap().remove("groups");
    let mut epoch = fixture.initial();
    let mut dirty = fixture.dirty();
    dirty["desired"] = desired.clone();
    dirty["enabled"] = json!(["A"]);
    epoch.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    let mut recovered = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        Ok(fixture.current(200))
    })
    .unwrap();
    let saved = fixture.document();
    let StartupApply::Subset(enabled) = recovered.consume_startup_apply(Some(&saved), &desired)
    else {
        panic!("exact recovered Shared members must replay their enabled subset");
    };
    assert_eq!(enabled, BTreeSet::from(["A".to_owned()]));
    assert!(
        matches!(
            recovered.consume_startup_apply(Some(&saved), &desired),
            StartupApply::Hold
        ),
        "same startup authority is consumed exactly once"
    );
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
    assert_eq!(saved["desired"], desired);
    assert_eq!(saved["enabled"], json!(["A"]));
    for case in [
        "stale",
        "partial-request",
        "unknown",
        "prefix",
        "duplicate",
        "malformed",
        "empty",
    ] {
        let mut store = saved.clone();
        let mut requested = desired.clone();
        match case {
            "stale" => requested["assignments"][0]["fps"] = json!(12),
            "partial-request" => {
                requested["assignments"].as_array_mut().unwrap().pop();
            }
            "unknown" => store["enabled"] = json!(["unknown"]),
            "prefix" => store["enabled"] = json!(["A-extra"]),
            "duplicate" => store["enabled"] = json!(["A", "A"]),
            "malformed" => store["enabled"] = json!([1]),
            "empty" => store["enabled"] = json!([]),
            _ => unreachable!(),
        }
        assert!(
            matches!(
                startup_decision(&store, &requested, StartupOrigin::Recovered),
                StartupApply::Hold
            ),
            "{case}"
        );
    }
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
    // Mutable adjacent-publication history cannot replace the bootstrap intent.
    let mut fresh = bootstrap_with(&fixture.store, &fixture.directory, |_| {
        Ok(fixture.current(300))
    })
    .unwrap();
    assert!(
        fresh.recovered_previous(),
        "crash at the clean recovery checkpoint retains exact replay authority after fresh scope proof"
    );
    let frozen = fixture.document();
    assert_eq!(frozen["desired"], saved["desired"]);
    assert_eq!(frozen["enabled"], saved["enabled"]);
    let mut changed = frozen.clone();
    changed["revision"] = json!(999);
    fresh.prepare_store(&fixture.store, &changed).unwrap();
    assert!(matches!(
        fresh.consume_startup_apply(Some(&changed), &desired),
        StartupApply::Hold
    ));
    assert_eq!(
        fixture.document(),
        frozen,
        "classification/projection does not publish or resurrect anything"
    );
    let blocked = Fixture::new();
    let mut old = blocked.initial();
    let mut dirty = blocked.dirty();
    let mut desired = shared_epoch_config(&blocked);
    desired.as_object_mut().unwrap().remove("groups");
    dirty["desired"] = desired;
    dirty["enabled"] = json!(["A"]);
    old.prepare_store(&blocked.store, &dirty).unwrap();
    blocked.save(&dirty);
    blocked.store.fail_next_directory_sync();
    assert!(
        bootstrap_with(&blocked.store, &blocked.directory, |_| Ok(
            blocked.current(200)
        ))
        .is_err()
    );
    assert_eq!(
        blocked.document(),
        dirty,
        "uncertain replay reservation cannot clear runtime ownership"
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

/// Decisions `manager/startup-replay-skips-user-stopped` and `manager/serve-starts-saved-intent`.
#[test]
fn startup_decision_origins_differ_only_on_an_unproven_store() {
    let fixture = Fixture::new();
    let desired = &fixture.clean["desired"];
    let mut changed = desired.clone();
    changed["assignments"][0]["fps"] = json!(12);
    let describe = |decision| match decision {
        StartupApply::Ordinary => "ordinary".to_owned(),
        StartupApply::Hold => "hold".to_owned(),
        StartupApply::Subset(enabled) => enabled.into_iter().collect::<Vec<_>>().join(","),
    };
    for (case, enabled, requested, expected_recovered, expected_clean) in [
        (
            "all enabled",
            json!(["Scene-A", "Scene-B"]),
            desired,
            "ordinary",
            "ordinary",
        ),
        (
            "subset enabled",
            json!(["Scene-B"]),
            desired,
            "Scene-B",
            "Scene-B",
        ),
        ("none enabled", json!([]), desired, "hold", "hold"),
        (
            "changed desired",
            json!(["Scene-A", "Scene-B"]),
            &changed,
            "hold",
            "ordinary",
        ),
        (
            "unknown output",
            json!(["unknown"]),
            desired,
            "hold",
            "ordinary",
        ),
        (
            "enabled is not an array",
            json!("Scene-B"),
            desired,
            "hold",
            "ordinary",
        ),
    ] {
        let mut saved = fixture.clean.clone();
        saved["enabled"] = enabled;
        let recovered = describe(startup_decision(
            &saved,
            requested,
            StartupOrigin::Recovered,
        ));
        let clean = describe(startup_decision(&saved, requested, StartupOrigin::Clean));
        assert_eq!(recovered, expected_recovered, "{case}, recovered start");
        assert_eq!(clean, expected_clean, "{case}, clean start");
        assert_eq!(
            describe(saved_intent_decision(Some(&saved), requested)),
            clean,
            "{case}, clean-start wrapper"
        );
    }
    assert!(matches!(
        saved_intent_decision(None, desired),
        StartupApply::Ordinary
    ));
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

/// Decision `manager/serve-starts-saved-intent`: after a crash the manager's own restore starts the saved
/// independent subset, like a Shared group's, instead of holding it.
#[test]
fn recovered_restore_starts_an_independent_enabled_subset() {
    let fixture = Fixture::new();
    let desired = fixture.clean["desired"].clone();
    let mut saved = fixture.clean.clone();
    saved["enabled"] = json!(["Scene-B"]);
    match startup_decision(&saved, &desired, StartupOrigin::Recovered) {
        StartupApply::Subset(enabled) => {
            assert_eq!(enabled.into_iter().collect::<Vec<_>>(), ["Scene-B"]);
        }
        _ => panic!("independent subset must start"),
    }
    saved["enabled"] = json!([]);
    assert!(matches!(
        startup_decision(&saved, &desired, StartupOrigin::Recovered),
        StartupApply::Hold
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn start_after_logout_seeds_intent_and_creates_clean_service_epoch() {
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
    assert!(store.read_service_epoch().unwrap().is_none());

    let saved_intent = intent::IntentStore::open(&intent_dir).unwrap();
    assert!(intent::seed_boot_store(&store, saved_intent.intent()).unwrap());
    let epoch = bootstrap_with(&store, &directory, |prior| {
        assert_eq!(prior, None);
        Ok(Current::synthetic(&store, &directory, 200))
    })
    .unwrap();
    assert!(!epoch.recovered_previous());
    assert_eq!(epoch.record["owner"]["manager"]["pid"], 200);
    assert!(epoch.record["startup_replay_revision"].is_null());
    assert!(store.read_service_epoch().unwrap().is_some());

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
    assert!(!server.unclean_owner);
}

/// Decision `packaging/dead-epoch-file-change-not-recovery`: a package upgrade renamed new files over the engine, the
/// launcher and the unit while the old manager ran, then the manager died.
/// The census proves the old epoch extinct, so the dirty Store is closed
/// clean (nothing is adopted) and the new manager starts from the saved
/// intent through the clean-start decision, as on a fresh boot.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_update_in_place_with_an_extinct_epoch_starts_clean_from_intent() {
    let fixture = Fixture::new();
    let mut old = fixture.initial();
    let dirty = fixture.dirty();
    old.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    drop(old);
    let updated = |pid| {
        let mut current = fixture.current(pid);
        current.owner["installed"]["engine"] = json!([7, 23, 101, 11, 0]);
        current.owner["installed"]["launcher_bytes"] = json!("launcher of the new release");
        current
    };
    let mut calls = 0;
    let epoch = bootstrap_with(&fixture.store, &fixture.directory, |prior| {
        assert_eq!(prior, Some(100));
        calls += 1;
        Ok(updated(200))
    })
    .unwrap();
    assert_eq!(
        calls, 2,
        "the census is refreshed before the Store is closed"
    );
    let mut expected = dirty;
    expected["runtime_active"] = json!(false);
    expected["revision"] = json!(16);
    assert_eq!(
        fixture.document(),
        expected,
        "the saved intent (desired, enabled) and facts stay exact; only the runtime marker clears"
    );
    assert!(
        !epoch.recovered_previous(),
        "nothing is recovered or adopted"
    );
    assert_eq!(
        epoch.status()["previous_updated_in_place"],
        json!(["engine", "launcher_bytes"])
    );
    assert_eq!(epoch.status()["automatic_supported"], true);
    assert!(epoch.record["startup_replay_revision"].is_null());
    assert_eq!(epoch.record["owner"]["manager"]["pid"], 200);
    // The clean-start decision on the closed Store: everything was enabled.
    assert!(matches!(
        saved_intent_decision(Some(&fixture.document()), &fixture.clean["desired"]),
        StartupApply::Ordinary
    ));
    // The new epoch is this release's: a later crash recovers ordinarily.
    let mut epoch = epoch;
    let dirty = {
        let mut next = fixture.document();
        next["runtime_active"] = json!(true);
        next["revision"] = json!(17);
        next
    };
    epoch.prepare_store(&fixture.store, &dirty).unwrap();
    fixture.save(&dirty);
    drop(epoch);
    let recovered =
        bootstrap_with(&fixture.store, &fixture.directory, |_| Ok(updated(300))).unwrap();
    assert!(recovered.recovered_previous());
    assert!(recovered.status()["previous_updated_in_place"].is_null());
    assert_eq!(fixture.document()["revision"], 18);
}

/// Decision `packaging/dead-epoch-file-change-not-recovery`: an update never excuses a live process of the old epoch.
/// The same census refusals hold, the Store and the epoch evidence stay.
#[cfg(target_os = "linux")]
#[test]
fn service_epoch_update_in_place_with_a_live_old_process_is_refused() {
    for case in [
        "manager-live-or-reused",
        "extra-old-member",
        "same-kernel-scope",
    ] {
        let fixture = Fixture::new();
        let mut epoch = fixture.initial();
        let dirty = fixture.dirty();
        epoch.prepare_store(&fixture.store, &dirty).unwrap();
        fixture.save(&dirty);
        if case == "same-kernel-scope" {
            epoch.record["owner"]["group"] = fixture.current(200).owner["group"].clone();
            fixture
                .store
                .replace_service_epoch(&serde_json::to_vec(&epoch.record).unwrap())
                .unwrap();
        }
        drop(epoch);
        let before = fixture.store.read().unwrap();
        let evidence = fixture.store.read_service_epoch().unwrap();
        let error = bootstrap_with(&fixture.store, &fixture.directory, |_| {
            let mut current = fixture.current(200);
            current.owner["installed"]["engine"] = json!([7, 23, 101, 11, 0]);
            current.owner["installed"]["fragment_bytes"] = json!("unit of the new release");
            match case {
                "manager-live-or-reused" => current.prior_pid_absent = false,
                "extra-old-member" => {
                    current.members.insert(101, (100, 101));
                }
                _ => {}
            }
            Ok(current)
        })
        .err()
        .unwrap_or_else(|| panic!("{case}: a live old process must refuse"));
        let message = format!("{error:#}");
        assert!(
            message.contains("engine, fragment_bytes (updated in place)")
                && message.contains("not proven extinct"),
            "{case}: {message}"
        );
        assert_eq!(fixture.store.read().unwrap(), before, "{case}");
        assert_eq!(
            fixture.store.read_service_epoch().unwrap(),
            evidence,
            "{case}"
        );
    }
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
                .admit(&fixture.store, &parsed.assignments()[0], &message, true)
                .unwrap(),
            Admission::Contained(wlr_content::ProjectKind::Scene)
        ));
    }
    let persisted: Value =
        serde_json::from_slice(&fixture.store.read_service_epoch().unwrap().unwrap()).unwrap();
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
    let members = census(&held).unwrap();
    assert!(
        members.contains_key(&pid),
        "a process in the candidate's scope is a service member"
    );
}
