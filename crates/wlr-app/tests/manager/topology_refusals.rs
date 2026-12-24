//! The cache of post-prepare Shared refusals (decision `shared/auto-topology`,
//! transition 7). The planner that merges outputs is K1/K2; the group is
//! placed in the topology here the way the plan builds it.
use super::*;
use crate::manager_runtime::tests::memory_roots;
use crate::manager_runtime::topology::{ProjectFacts, TopologyFacts};
use crate::manager_runtime::topology_refusals::{EngineVersion, Refusals, refusal_key};
#[cfg(target_os = "linux")]
use std::io::Write as _;
use wlr_control::protocol::SeparateReason;
#[cfg(target_os = "linux")]
use wlr_control::protocol::{Event, TransactionPhase};

/// The group `desk` over A and B as the plan places it, its generation
/// preparing (not active yet) and held in its scope; A and B owe the
/// accepted change's terminal event.
#[cfg(target_os = "linux")]
fn preparing_group() -> RuntimeFixture {
    let mut fixture = RuntimeFixture::new();
    let root = fixture.base.root.clone();
    let server = &mut fixture.base.server;
    let mut desired: Value = serde_json::from_slice(
        &Config {
            assignments: server.desired.values().cloned().collect(),
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    desired["groups"] = json!([{"id":"desk","members":["A","B"]}]);
    server.shared_desired =
        Some(Config::parse_shared_v2(&serde_json::to_vec(&desired).unwrap()).unwrap());
    server.enabled = ["A", "B"].map(String::from).into();
    server.persist(None, true).unwrap();
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let group = fixture.group.as_ref().unwrap();
    assert_ne!(group.worker.stage, Stage::Active);
    let ticket = group.worker.ticket;
    fixture
        .base
        .server
        .recovery
        .test_hold_generation(RESTART_KEY, ticket, &root);
    fixture
}

/// The root's `retired` receipt, written as the worker's `finish` writes it,
/// then the root's exit with a failure.
#[cfg(target_os = "linux")]
fn retire_root(fixture: &mut RuntimeFixture, error: &str, refusal: Option<&str>) {
    let group = fixture.group.as_mut().unwrap();
    let mut receipt = json!({"event":"retired","clean":true,"ok":false,"error":error,
        "request":group.worker.ticket.request,"connection":group.worker.ticket.connection});
    if let Some(refusal) = refusal {
        receipt["refusal"] = json!(refusal);
    }
    let mut line = serde_json::to_vec(&receipt).unwrap();
    line.push(b'\n');
    fixture.peer.write_all(&line).unwrap();
    kill_root(group);
}

#[cfg(target_os = "linux")]
fn failed_events(server: &Server) -> Vec<String> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Failed,
                ..
            } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(target_os = "linux")]
#[test]
fn shared_refusal_after_prepare_is_cached_and_separates_the_outputs_without_failure() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut fixture = preparing_group();
    let recipe = fixture.group.as_ref().unwrap().specification.members[0].clone();
    let request = fixture.group.as_ref().unwrap().worker.ticket.request;
    let revision = fixture.base.server.revision;
    retire_root(
        &mut fixture,
        "content unfit for a Shared process: unknown/output-local authored uniform \"g_Screen\"",
        Some(crate::manager_runtime::group_runtime::SHARED_CONTENT_REFUSAL),
    );
    let group = fixture.group.take().unwrap();
    let server = &mut fixture.base.server;
    seam::record_separate_starts();
    server.groups.insert("desk".into(), group);
    server
        .poll_groups()
        .expect("a refusal of the content is no manager-wide error");

    // The fact is cached under the recipe and content version.
    let key = refusal_key(&recipe);
    assert_eq!(
        server.refusals.cache().refused(&key),
        Some(SeparateReason::RefusedAfterPrepare)
    );
    // The outputs leave the group for processes of their own.
    assert!(
        server.desired_edit().groups.is_empty(),
        "group left the plan"
    );
    server.settle_transactions();
    for name in ["A", "B"] {
        assert!(server.launches().contains(&Launch::Output(name.into())));
        let output = &server.state.outputs[name];
        assert!(
            server.launch_stop(name).is_none() && output.last_failure.is_none(),
            "{name}: {output:?}"
        );
        // The change still owes its one terminal event, now per output.
        assert_eq!(server.rejections.owed(name), Some(revision));
    }
    assert!(!server.launches().contains(&Launch::Group("desk".into())));
    assert!(failed_events(server).is_empty(), "no intermediate failed");
    assert!(server.last_error.is_none());
    server.launch_owed(false).unwrap();
    assert!(
        seam::separate_starts().is_empty(),
        "the root still holds its scope"
    );
    // No restart of the refused group: it retires and frees its outputs.
    server
        .test_extinguish(RESTART_KEY, request, Instant::now())
        .unwrap();
    server.poll_groups().unwrap();
    assert!(server.groups.is_empty(), "the refusing generation retired");
    for name in ["A", "B"] {
        assert!(!server.output_held_by_group(name));
        let output = &server.state.outputs[name];
        assert!(
            server.launch_stop(name).is_none() && output.last_failure.is_none(),
            "{name}: {output:?}"
        );
    }
    server.launch_owed(false).unwrap();
    server.settle_transactions();
    let starts: Vec<_> = seam::separate_starts()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(starts, ["A", "B"]);
    assert!(server.launches().is_empty());
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(revision));
    }
    assert!(failed_events(server).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn an_activation_failure_is_not_cached() {
    for error in [
        "out of memory: failed to allocate the source texture",
        "group root exited with primary failure",
    ] {
        let mut fixture = preparing_group();
        let recipe = fixture.group.as_ref().unwrap().specification.members[0].clone();
        retire_root(&mut fixture, error, None);
        let group = fixture.group.take().unwrap();
        let server = &mut fixture.base.server;
        server.groups.insert("desk".into(), group);
        server
            .poll_groups()
            .expect("a group failure is not a manager-wide error");
        assert_eq!(
            server.refusals.cache().refused(&refusal_key(&recipe)),
            None,
            "{error}"
        );
        assert!(server.refusals.cache().is_empty(), "{error}");
        // The ordinary failure path: the group stays in the plan.
        assert_eq!(server.desired_edit().groups.len(), 1, "{error}");
    }
}

#[test]
fn the_worker_types_only_a_content_refusal() {
    use crate::manager_runtime::group_runtime::{SharedContentRefusal, refusal_kind};
    let refused: Result<()> =
        Err(anyhow::Error::new(SharedContentRefusal("uniform".into())).context("prepare"));
    assert_eq!(refusal_kind(&refused), Some("shared-content"));
    for other in ["out of memory", "device lost", "activation-failed"] {
        assert_eq!(refusal_kind(&Err(anyhow::anyhow!(other))), None, "{other}");
    }
    assert_eq!(refusal_kind(&Ok(())), None);
}

/// A restarted manager reads the cache in `Server::restore`, before the
/// start-up restore plans anything: the refused recipe is known at once.
#[test]
fn a_restarted_manager_reads_the_refusal_cache_before_planning() {
    let fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("A");
    let key = refusal_key(&assignment);
    let state = fixture.root.join("refusal-state");
    {
        let mut server = Server::restore(
            Store::open(&state).unwrap(),
            &state,
            crate::desktop_id::DesktopId::for_test(1),
        )
        .unwrap();
        server.memory_roots = memory_roots(&fixture.root);
        server
            .refusals
            .record(&server.store, key.clone())
            .expect("the cache is written");
    }
    let mut server = Server::restore(
        Store::reopen(&state).unwrap(),
        &state,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    server.memory_roots = memory_roots(&fixture.root);
    assert_eq!(
        server.refusals.cache().refused(&key),
        Some(SeparateReason::RefusedAfterPrepare)
    );
}

#[test]
fn a_content_or_engine_update_resets_the_refusal() {
    let fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("A");
    let key = refusal_key(&assignment);
    let state = fixture.root.join("refusal-cache");
    let store = Store::open(&state).unwrap();
    let mut refusals = Refusals::load(&store, EngineVersion::for_test("engine-1")).unwrap();
    refusals.record(&store, key.clone()).unwrap();
    assert!(refusals.cache().refused(&key).is_some());

    // Same engine: kept.
    let same = Refusals::load(&store, EngineVersion::for_test("engine-1")).unwrap();
    assert!(same.cache().refused(&key).is_some());
    // Another engine (an update, a new predicate version): dropped.
    let updated = Refusals::load(&store, EngineVersion::for_test("engine-2")).unwrap();
    assert!(updated.cache().is_empty());

    // Same recipe, but the wallpaper changed: another key.
    let project = assignment.project.join("project.json");
    fs::write(
        &project,
        br#"{"type":"scene","file":"scene.json","title":"v2"}"#,
    )
    .unwrap();
    let changed = refusal_key(&assignment);
    assert_ne!(changed, key);
    assert_eq!(same.cache().refused(&changed), None);
    // Frame rate, power and output are not part of the recipe.
    let mut other = assignment.clone();
    other.output = "B".into();
    other.fps = 24;
    assert_eq!(refusal_key(&other), changed);
}

/// A video or a page can be replaced under the same name, in place: its
/// `project.json` and directory stay as they were.
#[test]
fn a_replaced_main_file_is_another_content() {
    let fixture = super::super::tests::Fixture::new();
    for (kind, file) in [("video", "clip.mp4"), ("web", "index.html")] {
        let assignment = fixture.assignment(kind);
        let root = &assignment.project;
        fs::write(
            root.join("project.json"),
            format!(r#"{{"type":"{kind}","file":"{file}"}}"#),
        )
        .unwrap();
        fs::write(root.join(file), b"first").unwrap();
        let key = refusal_key(&assignment);
        assert_eq!(refusal_key(&assignment), key, "{kind}");
        fs::write(root.join(file), b"another").unwrap();
        assert_ne!(refusal_key(&assignment), key, "{kind}");
    }
}

/// A long raw recipe is recordable even when it exceeds the resolver's
/// dependency limit. The planner has no resolved key to look up.
#[cfg(target_os = "linux")]
#[test]
fn a_refusal_with_a_long_unresolvable_recipe_can_still_be_recorded() {
    let mut fixture = preparing_group();
    let root = fixture.base.root.clone();
    let mut recipe = fixture.group.as_ref().unwrap().specification.members[0].clone();
    for index in 0..64 {
        recipe.dependencies.insert(
            format!("dependency-{index:03}"),
            root.join(format!("{}-{index}", "d".repeat(200))),
        );
    }
    let server = &mut fixture.base.server;
    server
        .separate_refused_group("desk", &["A".into(), "B".into()], &recipe, "refused")
        .unwrap();
    assert_eq!(
        server.refusals.cache().refused(&refusal_key(&recipe)),
        Some(SeparateReason::RefusedAfterPrepare)
    );
    let facts = ProjectFacts::default();
    assert!(facts.refusal_key(&recipe).is_none());
    assert!(!server.refused(&recipe, &facts));
}

/// Review K6-2: the key compares what `compatible_recipe` compares. Two
/// presets with the same effective values (an alias) are one recipe: the
/// refusal of one makes the other refused too; fps and output do not count.
#[test]
fn a_refusal_covers_an_equivalent_preset_alias() {
    let fixture = super::super::tests::Fixture::new();
    let base = fixture.root.join("base");
    fs::create_dir(&base).unwrap();
    fs::write(
        base.join("project.json"),
        serde_json::to_vec(&json!({"type":"scene","file":"scene.json",
            "general":{"properties":{"flag":{"type":"bool","value":false}}}}))
        .unwrap(),
    )
    .unwrap();
    let preset = |name: &str| {
        let root = fixture.root.join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("project.json"),
            serde_json::to_vec(&json!({"dependency":"base","preset":{"flag":true}})).unwrap(),
        )
        .unwrap();
        root
    };
    let (first, second) = (preset("preset-a"), preset("preset-b"));
    let assignment = |output: &str, project: &std::path::Path, fps: u32| {
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":[{"output":output,
                "project":project,"fps":fps,"dependencies":[["base",base]]}]}))
            .unwrap(),
        )
        .unwrap()
        .assignments
        .remove(0)
    };
    let a = assignment("A", &first, 30);
    let b = assignment("B", &second, 15);
    let facts = ProjectFacts::default();
    let key = refusal_key(&a);
    assert_eq!(facts.refusal_key(&a).as_ref(), Some(&key));
    assert_eq!(facts.refusal_key(&b).as_ref(), Some(&key));
    assert_eq!(refusal_key(&b), key);
    // Another effective value is another recipe.
    let other = fixture.root.join("preset-c");
    fs::create_dir(&other).unwrap();
    fs::write(
        other.join("project.json"),
        serde_json::to_vec(&json!({"dependency":"base","preset":{"flag":false}})).unwrap(),
    )
    .unwrap();
    assert_ne!(refusal_key(&a), refusal_key(&assignment("C", &other, 30)));
}

/// A version-2 topology refusal cache is set aside and opens empty (не запускался)
#[test]
fn foreign_topology_refusal_cache_is_set_aside() {
    let fixture = super::super::tests::Fixture::new();
    let state = fixture.root.join("refusal-cache");
    let store = Store::open(&state).unwrap();
    let bytes = br#"{"version":2,"engine":"engine-1","refused":["fnv1a-v1:0123456789abcdef0123456789abcdef"]}"#;
    store.replace_topology_refusals(bytes).unwrap();

    let refusals = Refusals::load(&store, EngineVersion::for_test("engine-1")).unwrap();
    assert!(refusals.cache().is_empty());
    assert!(store.read_topology_refusals().unwrap().is_none());
    assert_eq!(
        fs::read(state.join("topology-refusals.json.old-v2")).unwrap(),
        bytes
    );
}
