//! The topology plan and its diff (decision `shared/auto-topology`): pure,
//! over fake content facts. No project is resolved, nothing is launched.
//!
//! The invariants are checked over every assignment of up to seven outputs
//! to four contents (two shareable wallpapers, one of them in two recipes,
//! and one that cannot be shared), the small exhaustive stand-in for a
//! property test (no new dependency).
use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use wlr_control::protocol::SeparateReason;

use super::*;
use crate::config::{Assignment, Config, shared::GroupLimits};

/// Facts from the project path alone: `/w/web` cannot be shared,
/// `/w/cursor` reads the pointer, the recipe is the project plus the frame rate.
struct Facts;

impl TopologyFacts for Facts {
    fn shareable(
        &self,
        assignment: &Assignment,
        global_pointer: bool,
    ) -> Result<(), SeparateReason> {
        match assignment.project.to_str() {
            Some("/w/web") => Err(SeparateReason::UnsupportedKind),
            Some("/w/cursor") if global_pointer && assignment.pointer => {
                Err(SeparateReason::Pointer)
            }
            _ => Ok(()),
        }
    }

    fn same_recipe(&self, first: &Assignment, other: &Assignment) -> bool {
        first.project == other.project && first.fps == other.fps
    }
}

const ON: Environment = Environment {
    shared_processes: true,
    shared_capability: true,
    pointer: true,
};

/// `(output, project, recipe)` as saved assignments, keyed by output. The
/// fixture planner treats a different frame rate as a different recipe.
fn assignments(list: &[(&str, &str, u8)]) -> BTreeMap<String, Assignment> {
    let values: Vec<_> = list
        .iter()
        .map(|(output, project, volume)| {
            json!({"output":output,"project":project,"fps":u32::from(*volume) + 1})
        })
        .collect();
    let document = json!({"version":crate::config::CURRENT_VERSION,"assignments":values});
    Config::parse(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .assignments
        .into_iter()
        .map(|assignment| (assignment.output.clone(), assignment))
        .collect()
}

fn plan(list: &[(&str, &str, u8)]) -> TopologyPlan {
    plan_topology(
        &assignments(list),
        &Facts,
        ON,
        &|_| false,
        &SharedProcesses::new(),
    )
}

fn shared(plan: &TopologyPlan) -> Vec<(String, Vec<String>)> {
    plan.processes()
        .iter()
        .filter_map(|process| match process {
            PlannedProcess::Shared { id, outputs } => Some((id.clone(), outputs.clone())),
            PlannedProcess::Separate { .. } => None,
        })
        .collect()
}

fn reason(plan: &TopologyPlan, output: &str) -> Option<SeparateReason> {
    match plan.process_of(output)? {
        PlannedProcess::Separate { reason, .. } => Some(reason.clone()),
        PlannedProcess::Shared { .. } => None,
    }
}

fn shared_part(id: &str, outputs: &[&str]) -> PlannedProcess {
    PlannedProcess::Shared {
        id: id.to_owned(),
        outputs: outputs.iter().map(|output| (*output).to_owned()).collect(),
    }
}

fn separate(output: &str, reason: SeparateReason) -> PlannedProcess {
    PlannedProcess::Separate {
        output: output.to_owned(),
        reason,
    }
}

/// Every plan of up to seven outputs over four contents keeps the
/// invariants of the decision.
#[test]
fn every_small_desktop_keeps_the_plan_invariants() {
    const CONTENTS: [(&str, u8); 4] = [("/w/a", 0), ("/w/a", 50), ("/w/b", 0), ("/w/web", 0)];
    let mut plans = 0;
    for count in 0..=7_u32 {
        for code in 0..CONTENTS.len().pow(count) {
            let names: Vec<String> = (0..count).map(|index| format!("O{index}")).collect();
            let mut rest = code;
            let list: Vec<(&str, &str, u8)> = names
                .iter()
                .map(|name| {
                    let (project, volume) = CONTENTS[rest % CONTENTS.len()];
                    rest /= CONTENTS.len();
                    (name.as_str(), project, volume)
                })
                .collect();
            let assignments = assignments(&list);
            let first = plan_topology(
                &assignments,
                &Facts,
                ON,
                &|_| false,
                &SharedProcesses::new(),
            );
            check_invariants(&assignments, &first);
            // Deterministic, and stable when planned again over itself.
            let again = plan_topology(
                &assignments,
                &Facts,
                ON,
                &|_| false,
                &SharedProcesses::new(),
            );
            assert_eq!(first, again, "{list:?}");
            let stable = plan_topology(&assignments, &Facts, ON, &|_| false, first.shared());
            assert_eq!(first, stable, "{list:?}");
            // Nothing to do between a plan and itself.
            assert!(
                diff_topology(&first, &first)
                    .iter()
                    .all(|action| matches!(action, TopologyAction::Keep(_))),
                "{list:?}"
            );
            plans += 1;
        }
    }
    assert_eq!(
        plans,
        (0..=7).map(|count| 4_usize.pow(count)).sum::<usize>()
    );
}

fn check_invariants(assignments: &BTreeMap<String, Assignment>, plan: &TopologyPlan) {
    let context = format!("{plan:?}");
    // Every output in exactly one process, nothing else.
    let mut seen = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for process in &plan.processes() {
        match process {
            PlannedProcess::Shared { id, outputs } => {
                assert!(GroupLimits::valid_id(id), "{context}");
                assert!(ids.insert(id.clone()), "unique id: {context}");
                assert!(
                    (GroupLimits::MIN_MEMBERS..=GroupLimits::MAX_MEMBERS).contains(&outputs.len()),
                    "part size: {context}"
                );
                assert!(
                    outputs.windows(2).all(|pair| pair[0] < pair[1]),
                    "{context}"
                );
                for output in outputs {
                    assert!(seen.insert(output.clone()), "one process: {context}");
                    assert!(
                        Facts.same_recipe(&assignments[&outputs[0]], &assignments[output]),
                        "one recipe per part: {context}"
                    );
                    assert!(
                        Facts.shareable(&assignments[output], true).is_ok(),
                        "{context}"
                    );
                }
            }
            PlannedProcess::Separate { output, reason } => {
                assert!(seen.insert(output.clone()), "one process: {context}");
                let assignment = &assignments[output];
                match reason {
                    SeparateReason::UnsupportedKind | SeparateReason::Pointer => {
                        assert_eq!(Facts.shareable(assignment, true), Err(reason.clone()));
                    }
                    SeparateReason::Alone | SeparateReason::RecipeDiffers => {
                        // Nobody else shares its recipe: it would be in a part.
                        assert!(
                            assignments.values().all(|other| other.output == *output
                                || Facts.shareable(other, true).is_err()
                                || !Facts.same_recipe(assignment, other)),
                            "maximal: {context}"
                        );
                        let same = assignments.values().any(|other| {
                            other.output != *output && other.project == assignment.project
                        });
                        assert_eq!(
                            *reason == SeparateReason::RecipeDiffers,
                            same,
                            "{output}: {context}"
                        );
                    }
                    other => panic!("unexpected reason {other:?}: {context}"),
                }
            }
        }
    }
    assert_eq!(
        seen,
        assignments.keys().cloned().collect::<BTreeSet<_>>(),
        "{context}"
    );
    // Parts of one recipe are as even as possible: ceil(n / 4) of them.
    let mut by_recipe: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (_, outputs) in shared(plan) {
        let first = &assignments[&outputs[0]];
        let key = format!("{}#{}", first.project.display(), first.fps);
        by_recipe.entry(key).or_default().push(outputs.len());
    }
    for sizes in by_recipe.values() {
        let total: usize = sizes.iter().sum();
        assert_eq!(
            sizes.len(),
            total.div_ceil(GroupLimits::MAX_MEMBERS),
            "{context}"
        );
        let (min, max) = (sizes.iter().min().unwrap(), sizes.iter().max().unwrap());
        assert!(max - min <= 1, "even parts: {context}");
    }
}

/// Decision `shared/auto-topology` (K0-2): more than four identical outputs
/// make ceil(n / 4) parts as even as possible, filled in name order; no part
/// of one.
#[test]
fn more_than_four_identical_outputs_split_evenly_in_name_order() {
    let five = plan(&[
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/a", 0),
        ("D", "/w/a", 0),
        ("E", "/w/a", 0),
    ]);
    assert_eq!(
        five.processes(),
        [
            shared_part("auto-1", &["A", "B", "C"]),
            shared_part("auto-2", &["D", "E"])
        ]
    );
    let nine: Vec<String> = (1..=9).map(|index| format!("O{index}")).collect();
    let list: Vec<_> = nine.iter().map(|name| (name.as_str(), "/w/a", 0)).collect();
    let sizes: Vec<usize> = shared(&plan(&list))
        .iter()
        .map(|(_, outputs)| outputs.len())
        .collect();
    assert_eq!(sizes, [3, 3, 3]);
    let four = plan(&[
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/a", 0),
        ("D", "/w/a", 0),
    ]);
    assert_eq!(
        four.processes(),
        [shared_part("auto-1", &["A", "B", "C", "D"])]
    );
}

/// Each reason to run separately, from the setting, the installation, the
/// content and the refusal cache.
#[test]
fn separate_reasons() {
    let list = [
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/web", 0),
        ("D", "/w/web", 0),
        ("E", "/w/cursor", 0),
        ("F", "/w/cursor", 0),
        ("G", "/w/a", 70),
        ("H", "/w/b", 0),
    ];
    let mixed = plan(&list);
    assert_eq!(
        shared(&mixed),
        [("auto-1".to_owned(), vec!["A".into(), "B".into()])]
    );
    assert_eq!(reason(&mixed, "C"), Some(SeparateReason::UnsupportedKind));
    assert_eq!(reason(&mixed, "E"), Some(SeparateReason::Pointer));
    assert_eq!(reason(&mixed, "G"), Some(SeparateReason::RecipeDiffers));
    assert_eq!(reason(&mixed, "H"), Some(SeparateReason::Alone));
    let assignments = assignments(&list);
    let off = plan_topology(
        &assignments,
        &Facts,
        Environment {
            shared_processes: false,
            pointer: true,
            shared_capability: true,
        },
        &|_| false,
        &SharedProcesses::new(),
    );
    assert!(off.processes().iter().all(|process| matches!(
        process,
        PlannedProcess::Separate {
            reason: SeparateReason::Disabled,
            ..
        }
    )));
    let undelegated = plan_topology(
        &assignments,
        &Facts,
        Environment {
            shared_processes: true,
            pointer: true,
            shared_capability: false,
        },
        &|_| false,
        &SharedProcesses::new(),
    );
    assert!(undelegated.processes().iter().all(|process| matches!(
        process,
        PlannedProcess::Separate {
            reason: SeparateReason::NoDelegation,
            ..
        }
    )));
    // A recipe a Shared process refused after preparing it stays separate
    // (transition 7).
    let refused = |assignment: &Assignment| Facts.same_recipe(assignment, &assignments["A"]);
    let after = plan_topology(&assignments, &Facts, ON, &refused, &SharedProcesses::new());
    assert!(shared(&after).is_empty());
    assert_eq!(
        reason(&after, "A"),
        Some(SeparateReason::RefusedAfterPrepare)
    );
    assert_eq!(
        reason(&after, "B"),
        Some(SeparateReason::RefusedAfterPrepare)
    );
}

/// A part keeps the id of the previous Shared process it overlaps most; a
/// new part takes the smallest `auto-N` no previous process uses, so a
/// retiring process's scope is never reused.
#[test]
fn ids_follow_the_previous_plan() {
    let previous = TopologyPlan::from_iter(vec![
        shared_part("desk", &["A", "B"]),
        shared_part("auto-1", &["X", "Y"]),
    ]);
    let list = [
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/a", 0),
        ("X", "/w/b", 0),
        ("Z", "/w/b", 0),
    ];
    let next = plan_topology(
        &assignments(&list),
        &Facts,
        ON,
        &|_| false,
        previous.shared(),
    );
    assert_eq!(
        shared(&next),
        [
            ("desk".to_owned(), vec!["A".into(), "B".into(), "C".into()]),
            ("auto-1".to_owned(), vec!["X".into(), "Z".into()]),
        ]
    );
    // Without overlap a new part does not take a previous id.
    let fresh = plan_topology(
        &assignments(&[("P", "/w/a", 0), ("Q", "/w/a", 0)]),
        &Facts,
        ON,
        &|_| false,
        previous.shared(),
    );
    assert_eq!(
        shared(&fresh),
        [("auto-2".to_owned(), vec!["P".into(), "Q".into()])]
    );
}

fn plans(processes: Vec<PlannedProcess>) -> TopologyPlan {
    TopologyPlan::from_iter(processes)
}

/// Review K1-1: an output moves once. Into another Shared process it moves
/// by `Merge` alone (no `Detach`, no second launch); `Detach` is only for a
/// process of its own, and its launch is part of the detach.
#[test]
fn an_output_moves_once() {
    // (1) g1[A,B,C,D] -> g1[A,B,C] + g2[D,E]: g1 is kept, D and E merge into
    // g2; D is not detached first.
    assert_eq!(
        diff_topology(
            &plans(vec![shared_part("g1", &["A", "B", "C", "D"])]),
            &plans(vec![
                shared_part("g1", &["A", "B", "C"]),
                shared_part("g2", &["D", "E"]),
            ]),
        ),
        [
            TopologyAction::Keep(shared_part("g1", &["A", "B", "C"])),
            TopologyAction::Merge {
                into: "g2".into(),
                outputs: vec!["D".into(), "E".into()],
            },
        ]
    );
    // (2) separate A and B -> g1[A,B]: one merge, no retire, no launch.
    assert_eq!(
        diff_topology(
            &plans(vec![
                separate("A", SeparateReason::Alone),
                separate("B", SeparateReason::Alone),
            ]),
            &plans(vec![shared_part("g1", &["A", "B"])]),
        ),
        [TopologyAction::Merge {
            into: "g1".into(),
            outputs: vec!["A".into(), "B".into()],
        }]
    );
    // (3) the same members: kept under the same id.
    assert_eq!(
        diff_topology(
            &plans(vec![shared_part("g1", &["A", "B"])]),
            &plans(vec![shared_part("g1", &["A", "B"])]),
        ),
        [TopologyAction::Keep(shared_part("g1", &["A", "B"]))]
    );
}

/// Transition 2 and the rest: a detach to a process of its own (no extra
/// launch), a new output beside, a gone output retiring.
#[test]
fn detaches_launches_and_retirements() {
    let three = plans(vec![shared_part("g1", &["A", "B", "C"])]);
    let left = plans(vec![
        shared_part("g1", &["A", "B"]),
        separate("C", SeparateReason::RecipeDiffers),
    ]);
    assert_eq!(
        diff_topology(&three, &left),
        [
            TopologyAction::Detach {
                process: "g1".into(),
                output: "C".into(),
            },
            TopologyAction::Keep(shared_part("g1", &["A", "B"])),
        ]
    );
    let grown = plans(vec![
        shared_part("g1", &["A", "B", "D"]),
        separate("E", SeparateReason::Alone),
    ]);
    assert_eq!(
        diff_topology(&left, &grown),
        [
            TopologyAction::Merge {
                into: "g1".into(),
                outputs: vec!["D".into()],
            },
            TopologyAction::Launch(separate("E", SeparateReason::Alone)),
            TopologyAction::Retire(separate("C", SeparateReason::RecipeDiffers)),
        ]
    );
    // Splitting a process apart: every output detaches, nothing else.
    assert_eq!(
        diff_topology(
            &plans(vec![shared_part("g1", &["A", "B"])]),
            &plans(vec![
                separate("A", SeparateReason::Disabled),
                separate("B", SeparateReason::Disabled),
            ]),
        ),
        [
            TopologyAction::Detach {
                process: "g1".into(),
                output: "A".into(),
            },
            TopologyAction::Detach {
                process: "g1".into(),
                output: "B".into(),
            },
        ]
    );
    // A process none of whose outputs is shown any more retires.
    assert_eq!(
        diff_topology(&plans(vec![shared_part("g1", &["A", "B"])]), &plans(vec![])),
        [TopologyAction::Retire(shared_part("g1", &["A", "B"]))]
    );
}

/// A temporary directory with wallpaper projects, removed on drop.
struct Projects(std::path::PathBuf);

impl Projects {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "wlr-topology-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    /// A scene whose objects are `objects`, in project `name`.
    fn scene(&self, name: &str, objects: serde_json::Value) -> std::path::PathBuf {
        let root = self.0.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("scene.json"),
            serde_json::to_vec(&json!({
                "general":{"orthogonalprojection":{"width":320,"height":180}},
                "objects":objects
            }))
            .unwrap(),
        )
        .unwrap();
        root
    }

    fn web(&self, name: &str) -> std::path::PathBuf {
        let root = self.0.join(name);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("project.json"),
            br#"{"type":"web","file":"index.html"}"#,
        )
        .unwrap();
        std::fs::write(root.join("index.html"), b"<html></html>").unwrap();
        root
    }
}

impl Drop for Projects {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn saved(values: Vec<serde_json::Value>) -> BTreeMap<String, Assignment> {
    let document = json!({"version":crate::config::CURRENT_VERSION,"assignments":values});
    Config::parse(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .assignments
        .into_iter()
        .map(|assignment| (assignment.output.clone(), assignment))
        .collect()
}

/// Decision `shared/auto-topology` (N22) over real projects: a scene that
/// does not read the cursor merges, one whose script reads
/// `cursorScreenPosition` stays separate (`pointer`); a Web page merges, its
/// pointer goes to each output's own view (decision `shared/web-groups`);
/// another placement is another recipe.
#[test]
fn real_projects_merge_unless_they_read_the_pointer() {
    let projects = Projects::new();
    let calm = projects.scene(
        "calm",
        json!([{"name":"clock","text":{"value":"12:00",
            "script":"export function update(v){return v}"}}]),
    );
    let cursor = projects.scene(
        "cursor",
        json!([{"name":"clock","text":{"value":"12:00",
            "script":"export function update(v){return String(input.cursorScreenPosition.x)}"}}]),
    );
    let web = projects.web("page");
    let assignments = saved(vec![
        json!({"output":"A","project":calm}),
        json!({"output":"B","project":calm}),
        json!({"output":"C","project":cursor}),
        json!({"output":"D","project":cursor}),
        json!({"output":"F","project":web}),
        json!({"output":"G","project":web}),
        json!({"output":"H","project":calm,"fit":"contain"}),
    ]);
    let facts = ProjectFacts::default();
    let plan = plan_topology(
        &assignments,
        &facts,
        ON,
        &|_| false,
        &SharedProcesses::new(),
    );
    assert_eq!(
        shared(&plan),
        [
            ("auto-1".to_owned(), vec!["A".into(), "B".into()]),
            ("auto-2".to_owned(), vec!["F".into(), "G".into()]),
        ],
        "{plan:?}"
    );
    assert_eq!(reason(&plan, "C"), Some(SeparateReason::Pointer));
    assert_eq!(reason(&plan, "D"), Some(SeparateReason::Pointer));
    assert_eq!(reason(&plan, "H"), Some(SeparateReason::RecipeDiffers));
}

/// Decision `shared/web-groups`: with pointer input on for both outputs a
/// pair of equal Web wallpapers is one group (each output's events go to its
/// own view), while a pair of parallax scenes stays separate (`pointer`).
#[test]
fn web_pair_with_pointer_enabled_is_planned_into_one_group() {
    let projects = Projects::new();
    let web = projects.web("page");
    let parallax = projects.scene("parallax", json!([]));
    std::fs::write(
        parallax.join("scene.json"),
        br#"{"general":{"cameraparallax":true,"orthogonalprojection":{"width":320,"height":180}},"objects":[]}"#,
    )
    .unwrap();
    let assignments = saved(vec![
        json!({"output":"A","project":web,"pointer":true}),
        json!({"output":"B","project":web,"pointer":true}),
        json!({"output":"C","project":parallax,"pointer":true}),
        json!({"output":"D","project":parallax,"pointer":true}),
    ]);
    let plan = plan_topology(
        &assignments,
        &ProjectFacts::default(),
        ON,
        &|_| false,
        &SharedProcesses::new(),
    );
    assert_eq!(
        shared(&plan),
        [("auto-1".to_owned(), vec!["A".into(), "B".into()])],
        "{plan:?}"
    );
    assert_eq!(reason(&plan, "C"), Some(SeparateReason::Pointer));
    assert_eq!(reason(&plan, "D"), Some(SeparateReason::Pointer));
}

#[test]
fn pointer_toggle_topology_keeps_video_shared_and_groups_scene_when_disabled() {
    let projects = Projects::new();
    let cursor = projects.scene(
        "cursor",
        json!([{"name":"clock","text":{"value":"12:00",
            "script":"export function update(v){return String(input.cursorScreenPosition.x)}"}}]),
    );
    let video = projects.0.join("video");
    std::fs::create_dir(&video).unwrap();
    std::fs::write(
        video.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    std::fs::write(video.join("clip.mp4"), b"").unwrap();

    let plan_for = |global_pointer, scene_pointer| {
        let assignments = saved(vec![
            json!({"output":"A","project":video}),
            json!({"output":"B","project":video}),
            json!({"output":"C","project":cursor,"pointer":scene_pointer}),
            json!({"output":"D","project":cursor,"pointer":scene_pointer}),
        ]);
        let environment = Environment {
            pointer: global_pointer,
            ..ON
        };
        plan_topology(
            &assignments,
            &ProjectFacts::default(),
            environment,
            &|_| false,
            &SharedProcesses::new(),
        )
    };
    let enabled = plan_for(true, true);
    assert_eq!(reason(&enabled, "C"), Some(SeparateReason::Pointer));
    assert_eq!(reason(&enabled, "D"), Some(SeparateReason::Pointer));
    assert_eq!(
        enabled.process_of("A"),
        enabled.process_of("B"),
        "Video outputs should share with input enabled: {enabled:?}",
    );
    assert!(matches!(
        enabled.process_of("A"),
        Some(PlannedProcess::Shared { .. }),
    ));

    for (global, local) in [(false, true), (true, false)] {
        let disabled = plan_for(global, local);
        assert_eq!(disabled.process_of("A"), enabled.process_of("A"));
        assert_eq!(disabled.process_of("C"), disabled.process_of("D"));
        assert!(matches!(
            disabled.process_of("C"),
            Some(PlannedProcess::Shared { .. }),
        ));
    }
}

/// Review K1-2: an output of a running Shared process that the target shows
/// nowhere (stopped, removed, forgotten) is released while the process keeps
/// running for the others.
#[test]
fn an_output_shown_nowhere_is_released() {
    assert_eq!(
        diff_topology(
            &plans(vec![shared_part("g1", &["A", "B", "C"])]),
            &plans(vec![shared_part("g1", &["A", "B"])]),
        ),
        [
            TopologyAction::Release {
                process: "g1".into(),
                output: "C".into(),
            },
            TopologyAction::Keep(shared_part("g1", &["A", "B"])),
        ]
    );
    assert_eq!(
        diff_topology(
            &plans(vec![shared_part("g1", &["A", "B"])]),
            &plans(vec![shared_part("g2", &["A", "C"])]),
        ),
        [
            TopologyAction::Release {
                process: "g1".into(),
                output: "B".into(),
            },
            TopologyAction::Merge {
                into: "g2".into(),
                outputs: vec!["A".into(), "C".into()],
            },
        ]
    );
}

/// Review K2b-1: the one output left of a running Shared process keeps it
/// (a process of one, the same id), so only the leaving output moves; when
/// the setting is off the one left runs separately too. A new process still
/// needs two.
#[test]
fn the_one_output_left_keeps_its_process() {
    let desk = TopologyPlan::from_iter(vec![shared_part("desk", &["A", "B"])]);
    // B gets another wallpaper.
    let changed = assignments(&[("A", "/w/a", 0), ("B", "/w/b", 0)]);
    let running = Running(BTreeMap::from([("desk".into(), changed["A"].clone())]));
    let next = plan_topology(&changed, &running, ON, &|_| false, desk.shared());
    assert_eq!(
        next.processes(),
        [
            shared_part("desk", &["A"]),
            separate("B", SeparateReason::Alone)
        ]
    );
    // Exactly one move: B detaches; desk with A is kept as it runs.
    assert_eq!(
        diff_topology(&desk, &next),
        [
            TopologyAction::Detach {
                process: "desk".into(),
                output: "B".into(),
            },
            TopologyAction::Keep(shared_part("desk", &["A"])),
        ],
        "nothing for A"
    );
    // Planned again over itself, the process of one stays.
    assert_eq!(
        plan_topology(&changed, &Facts, ON, &|_| false, next.shared()),
        next
    );
    // Without a previous process, one output is never a new one.
    assert_eq!(
        plan_topology(&changed, &Facts, ON, &|_| false, &SharedProcesses::new()).processes(),
        [
            separate("A", SeparateReason::Alone),
            separate("B", SeparateReason::Alone)
        ]
    );
    // A previous plan whose root never launched has no process to keep.
    assert_eq!(
        plan_topology(&changed, &Facts, ON, &|_| false, desk.shared()).processes(),
        plan_topology(&changed, &Facts, ON, &|_| false, &SharedProcesses::new()).processes(),
    );
    // The setting off: every output separately, the one left included.
    let off = plan_topology(
        &changed,
        &Facts,
        Environment {
            shared_processes: false,
            pointer: true,
            shared_capability: true,
        },
        &|_| false,
        desk.shared(),
    );
    assert_eq!(
        diff_topology(&desk, &off),
        [
            TopologyAction::Detach {
                process: "desk".into(),
                output: "A".into(),
            },
            TopologyAction::Detach {
                process: "desk".into(),
                output: "B".into(),
            },
        ]
    );
}

/// Review K1b-1 (N22): a scene without parallax or scripts whose effect
/// reads `g_PointerPosition` reads the pointer: two outputs with it run as
/// two separate processes (`pointer`); the same scene with a shader that
/// does not, merges.
#[test]
fn a_pointer_uniform_keeps_a_scene_separate() {
    let projects = Projects::new();
    let scene = |name: &str, uniform: &str| {
        let root = projects.scene(
            name,
            json!([{"image":"models/plain.json",
                "effects":[{"file":"effects/look/effect.json"}]}]),
        );
        for dir in ["models", "materials", "shaders", "effects/look"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(
            root.join("models/plain.json"),
            br#"{"material":"materials/plain.json"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("materials/plain.json"),
            br#"{"passes":[{"shader":"plain"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("materials/look.json"),
            br#"{"passes":[{"shader":"look"}]}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("effects/look/effect.json"),
            br#"{"passes":[{"material":"materials/look.json"}]}"#,
        )
        .unwrap();
        std::fs::write(root.join("shaders/plain.frag"), "void main() {}\n").unwrap();
        std::fs::write(
            root.join("shaders/look.frag"),
            format!("uniform vec2 {uniform};\nvoid main() {{}}\n"),
        )
        .unwrap();
        root
    };
    let pointer = scene("pointer", "g_PointerPosition");
    let calm = scene("calm", "g_Time");
    let assignments = saved(vec![
        json!({"output":"A","project":pointer}),
        json!({"output":"B","project":pointer}),
        json!({"output":"C","project":calm}),
        json!({"output":"D","project":calm}),
    ]);
    let plan = plan_topology(
        &assignments,
        &ProjectFacts::default(),
        ON,
        &|_| false,
        &SharedProcesses::new(),
    );
    assert_eq!(
        reason(&plan, "A"),
        Some(SeparateReason::Pointer),
        "{plan:?}"
    );
    assert_eq!(
        reason(&plan, "B"),
        Some(SeparateReason::Pointer),
        "{plan:?}"
    );
    assert_eq!(
        shared(&plan),
        [("auto-1".to_owned(), vec!["C".into(), "D".into()])],
        "{plan:?}"
    );
}

/// Fake facts plus the recipe each running Shared process shows.
struct Running(BTreeMap<String, Assignment>);

impl TopologyFacts for Running {
    fn shareable(
        &self,
        assignment: &Assignment,
        global_pointer: bool,
    ) -> Result<(), SeparateReason> {
        Facts.shareable(assignment, global_pointer)
    }

    fn same_recipe(&self, first: &Assignment, other: &Assignment) -> bool {
        Facts.same_recipe(first, other)
    }

    fn running_recipe(&self, id: &str) -> Option<Assignment> {
        self.0.get(id).cloned()
    }
}

/// Review K1b-2: a running process keeps only the outputs whose recipe is
/// the one it shows. desk[A,B] shows /w/a: when A's recipe changes, B keeps
/// desk alone and A detaches (not the other way round by name); when A's
/// recipe changes and B goes, A detaches too; when B's changes, A keeps it.
#[test]
fn a_running_process_keeps_only_its_own_recipe() {
    let desk = TopologyPlan::from_iter(vec![shared_part("desk", &["A", "B"])]);
    let shows = Running(BTreeMap::from([(
        "desk".to_owned(),
        assignments(&[("A", "/w/a", 0)])["A"].clone(),
    )]));
    let a_changed = assignments(&[("A", "/w/a", 50), ("B", "/w/a", 0)]);
    let next = plan_topology(&a_changed, &shows, ON, &|_| false, desk.shared());
    assert_eq!(
        next.processes(),
        [
            separate("A", SeparateReason::RecipeDiffers),
            shared_part("desk", &["B"])
        ]
    );
    assert_eq!(
        diff_topology(&desk, &next),
        [
            TopologyAction::Detach {
                process: "desk".into(),
                output: "A".into(),
            },
            TopologyAction::Keep(shared_part("desk", &["B"])),
        ],
        "nothing for B"
    );
    // A changes and B goes: A does not keep the process with a recipe it
    // does not show.
    let a_alone = assignments(&[("A", "/w/a", 50)]);
    let next = plan_topology(&a_alone, &shows, ON, &|_| false, desk.shared());
    assert_eq!(next.processes(), [separate("A", SeparateReason::Alone)]);
    assert!(
        diff_topology(&desk, &next).contains(&TopologyAction::Detach {
            process: "desk".into(),
            output: "A".into(),
        })
    );
    // B changes: A keeps desk, exactly one detach.
    let b_changed = assignments(&[("A", "/w/a", 0), ("B", "/w/b", 0)]);
    let next = plan_topology(&b_changed, &shows, ON, &|_| false, desk.shared());
    assert_eq!(
        next.processes(),
        [
            shared_part("desk", &["A"]),
            separate("B", SeparateReason::Alone)
        ]
    );
    assert_eq!(
        diff_topology(&desk, &next)
            .iter()
            .filter(|action| !matches!(action, TopologyAction::Keep(_)))
            .count(),
        1
    );
}

/// Review K1b-3: a new output with the same recipe joins without moving the
/// members of a running process more than the even split needs.
/// g1[A,B,C,D] + "0": parts of 3 and 2, g1 keeps three of its own and
/// exactly one of A..D moves.
#[test]
fn a_new_output_moves_as_few_kept_members_as_the_split_needs() {
    let g1 = TopologyPlan::from_iter(vec![shared_part("g1", &["A", "B", "C", "D"])]);
    let five = assignments(&[
        ("0", "/w/a", 0),
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/a", 0),
        ("D", "/w/a", 0),
    ]);
    let next = plan_topology(&five, &Facts, ON, &|_| false, g1.shared());
    assert_eq!(
        shared(&next),
        [
            ("auto-1".to_owned(), vec!["0".into(), "D".into()]),
            ("g1".to_owned(), vec!["A".into(), "B".into(), "C".into()]),
        ]
    );
    let moved: Vec<&str> = ["A", "B", "C", "D"]
        .into_iter()
        .filter(|output| {
            !matches!(
                next.process_of(output),
                Some(PlannedProcess::Shared { id, .. }) if id == "g1"
            )
        })
        .collect();
    assert_eq!(moved, ["D"]);
}

/// A queued replacement and the process it would displace overlap in the
/// previous topology. When the user reselects the shown recipe, each output
/// still gets exactly one planned process (decision `shared/output-owners`).
#[test]
fn a_showing_process_and_its_queued_replacement_cannot_claim_the_same_outputs() {
    let outputs: BTreeSet<String> = ["A", "B", "C"].map(String::from).into();
    let previous =
        SharedProcesses::from(["auto-1", "desk"].map(|id| (id.to_owned(), outputs.clone())));
    let five = assignments(&[
        ("A", "/w/a", 0),
        ("B", "/w/a", 0),
        ("C", "/w/a", 0),
        ("D", "/w/a", 0),
        ("E", "/w/a", 0),
    ]);
    let shows = Running(BTreeMap::from([("desk".to_owned(), five["A"].clone())]));
    let next = plan_topology(&five, &shows, ON, &|_| false, &previous);
    assert_eq!(
        next.processes(),
        [
            shared_part("desk", &["A", "B", "C"]),
            shared_part("auto-2", &["D", "E"]),
        ]
    );
}

/// Review K1b-1a/b (N22): a pointer uniform reached through a particle
/// system's material, or only through a shader `#include`, keeps the scene
/// separate (`pointer`) on two outputs.
#[test]
fn a_pointer_uniform_in_particles_or_includes_keeps_a_scene_separate() {
    let projects = Projects::new();
    let particle = projects.scene("particle", json!([{"particle":"particles/sparks.json"}]));
    let include = projects.scene("include", json!([{"image":"models/plain.json"}]));
    for root in [&particle, &include] {
        for dir in ["shaders/common", "particles", "materials", "models"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
    }
    std::fs::write(
        particle.join("particles/sparks.json"),
        br#"{"material":"materials/spark.json"}"#,
    )
    .unwrap();
    std::fs::write(
        particle.join("materials/spark.json"),
        br#"{"passes":[{"shader":"spark"}]}"#,
    )
    .unwrap();
    std::fs::write(
        particle.join("shaders/spark.frag"),
        "uniform vec2 g_PointerPosition;\nvoid main() {}\n",
    )
    .unwrap();
    std::fs::write(
        include.join("models/plain.json"),
        br#"{"material":"materials/look.json"}"#,
    )
    .unwrap();
    std::fs::write(
        include.join("materials/look.json"),
        br#"{"passes":[{"shader":"look"}]}"#,
    )
    .unwrap();
    std::fs::write(
        include.join("shaders/common/pointer.h"),
        "uniform vec2 g_PointerPosition;\n",
    )
    .unwrap();
    std::fs::write(
        include.join("shaders/look.frag"),
        "#include \"common/pointer.h\"\nvoid main() {}\n",
    )
    .unwrap();
    let assignments = saved(vec![
        json!({"output":"A","project":particle}),
        json!({"output":"B","project":particle}),
        json!({"output":"C","project":include}),
        json!({"output":"D","project":include}),
    ]);
    let plan = plan_topology(
        &assignments,
        &ProjectFacts::default(),
        ON,
        &|_| false,
        &SharedProcesses::new(),
    );
    for output in ["A", "B", "C", "D"] {
        assert_eq!(
            reason(&plan, output),
            Some(SeparateReason::Pointer),
            "{plan:?}"
        );
    }
}

/// One id is one process and an output has one place, whatever is put in.
#[test]
fn a_plan_holds_no_id_and_no_output_twice() {
    let plan = TopologyPlan::from_iter(vec![
        shared_part("auto-1", &["A", "B"]),
        separate("C", SeparateReason::Alone),
        shared_part("auto-1", &["C"]),
        shared_part("auto-2", &["B"]),
        separate("A", SeparateReason::Alone),
    ]);
    assert_eq!(
        plan.processes(),
        [
            separate("A", SeparateReason::Alone),
            shared_part("auto-2", &["B"]),
            shared_part("auto-1", &["C"]),
        ]
    );
}
