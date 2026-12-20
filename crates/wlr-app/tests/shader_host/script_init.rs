//! A live SceneScript load opens the shader pool before `init` answers: stop
//! and script failures during `init` still retire it and report as before.
use super::*;
use crate::scene_script_live::{
    Clock, after_init, load,
    tests::{Project, shader_worker, square, worker},
};
use wlr_content::shader::worker::{CleanupError, ShaderWorkerCleanup};

/// A speculative shader worker whose retirement is confirmed on the retry.
#[derive(Debug)]
struct ConfirmedLate;

impl ShaderWorkerCleanup for ConfirmedLate {
    fn retry_retire(&mut self, _deadline: Instant) -> std::result::Result<(), CleanupError> {
        Ok(())
    }
}

#[test]
fn a_script_failure_wins_over_a_late_confirmed_retirement() {
    // What `prepare_scene` returns when `init` failed (no scene) and a
    // speculative worker's retirement was confirmed only on the retry.
    let unconfirmed = ContentError::ShaderWorkerCleanupUnconfirmed {
        asset: "shaders/plain.frag".into(),
        reason: "speculative shader worker did not exit".into(),
        cleanup: Box::new(ConfirmedLate),
        load_error: None,
    };
    let prepared = retire_preparation::<Option<()>>(
        with_pool_retirement(Err(unconfirmed), Ok(())),
        None,
        &wlr_platform::StopToken::default(),
        Duration::ZERO,
    )
    .expect("retirement was confirmed")
    .map(Some)
    .context("preparing scene with the trusted CPU shader worker");
    assert!(prepared.is_err(), "the confirmed retirement still fails");
    let error = after_init(
        prepared,
        Some(anyhow::anyhow!(
            "unsupported capability: SceneScript API top-level await"
        )),
    )
    .expect_err("the script failure is reported");
    assert_eq!(
        format!("{error:#}"),
        "unsupported capability: SceneScript API top-level await"
    );
}

#[test]
fn a_stop_wins_over_a_script_failure() {
    let stopped = after_init::<()>(Ok(None), Some(anyhow::anyhow!("script failed")));
    assert!(matches!(stopped, Ok(None)));
    let init_stopped = after_init::<()>(Ok(Some(None)), None);
    assert!(matches!(init_stopped, Ok(None)));
}

/// Child processes of this test process; nextest runs each test alone.
fn children() -> Vec<u32> {
    std::fs::read_dir("/proc/self/task")
        .expect("own tasks")
        .flat_map(|task| {
            std::fs::read_to_string(task.expect("task entry").path().join("children"))
                .unwrap_or_default()
                .split_whitespace()
                .map(|pid| pid.parse().expect("numeric child pid"))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Children running the shader worker executable. An exited child has no
/// executable to compare, so this sees only live ones; exited but unreaped
/// shader children are covered where the pool is the only child source
/// (`a_failed_init_retires_the_pool_before_preparation_returns`).
fn shader_children() -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let shader = std::fs::metadata(shader_worker()).expect("shader worker executable");
    children()
        .into_iter()
        .filter(|pid| {
            std::fs::metadata(format!("/proc/{pid}/exe"))
                .is_ok_and(|exe| (exe.dev(), exe.ino()) == (shader.dev(), shader.ino()))
        })
        .collect()
}

#[test]
fn stop_during_init_retires_the_pool_and_reports_it_clean() {
    let project = Project::new(serde_json::json!([square(
        "export function update(v) { return v; }"
    )]));
    let resolved = project.resolved();
    let plan = wlr_content::SceneScriptPlan::read(&resolved, None)
        .unwrap()
        .expect("scene has scripts");
    let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let stop = wlr_platform::StopToken::default();
    let mut init_ran = false;
    let prepared = wlr_content::shader::with_scene_shader_prefetch_threads(2, || {
        prepare_scene(
            crate::shader_host::ShaderWorker::uncached(&shader_worker()),
            &stop,
            Some(&control),
            |options| {
                plan.load_live_speculative(
                    &resolved,
                    None,
                    wlr_content::SceneCpuBudget::default(),
                    Some(options),
                    || {
                        init_ran = true;
                        // The host stops while `init` has not answered.
                        stop.stop();
                        None::<wlr_script::SceneOutcome>
                    },
                    |outcome| outcome,
                )
            },
        )
    })
    .expect("a stop is not an error");
    assert!(init_ran);
    assert!(prepared.is_none());
    assert!(children().is_empty(), "no shader child after preparation");
    control.finish(&Ok(())).unwrap();
    let events: Vec<_> = events.try_iter().collect();
    assert_eq!(events[0]["event"], "preparing-content", "{events:?}");
    let retired = events
        .iter()
        .find(|event| event["event"] == "retired")
        .expect("the worker reports its retirement");
    assert_eq!(retired["clean"], true, "{events:?}");
}

#[test]
fn a_failed_init_retires_the_pool_before_preparation_returns() {
    // What `load` runs when `init` fails: `init` answers `None` without a stop
    // (the script error stays with `load`), so the helpers finish their
    // requests instead of cancelling them.
    let project = Project::new(serde_json::json!([square(
        "export function update(v) { return v; }"
    )]));
    let resolved = project.resolved();
    let plan = wlr_content::SceneScriptPlan::read(&resolved, None)
        .unwrap()
        .expect("scene has scripts");
    let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let stop = wlr_platform::StopToken::default();
    let prepared = wlr_content::shader::with_scene_shader_prefetch_threads(2, || {
        prepare_scene(
            crate::shader_host::ShaderWorker::uncached(&shader_worker()),
            &stop,
            Some(&control),
            |options| {
                plan.load_live_speculative(
                    &resolved,
                    None,
                    wlr_content::SceneCpuBudget::default(),
                    Some(options),
                    || None::<wlr_script::SceneOutcome>,
                    |outcome| outcome,
                )
            },
        )
    });
    assert!(
        matches!(prepared, Ok(Some(None))),
        "the pool retires as an ordinary end"
    );
    assert!(children().is_empty(), "no shader child after preparation");
    control.finish(&Ok(())).unwrap();
    let events: Vec<_> = events.try_iter().collect();
    assert_eq!(events[0]["event"], "preparing-content", "{events:?}");
    let retired = events
        .iter()
        .find(|event| event["event"] == "retired")
        .expect("the worker reports its retirement");
    assert_eq!(retired["clean"], true, "{events:?}");
}

#[test]
fn a_script_failure_during_init_is_reported_as_the_script_error() {
    let project = Project::new(serde_json::json!([square(
        "await new Promise(() => {}); export function update(v) { return v; }"
    )]));
    let Err(error) = load(
        &project.resolved(),
        None,
        Some(&worker()),
        Clock::Fixed(0),
        30,
        wlr_content::SceneCpuBudget::default(),
        Some(crate::shader_host::ShaderWorker::uncached(&shader_worker())),
        &wlr_platform::StopToken::default(),
        None,
    ) else {
        panic!("top-level await is refused");
    };
    let text = format!("{error:#}");
    assert!(
        text.contains("unsupported capability: SceneScript API top-level await"),
        "{text}"
    );
    assert!(!text.contains("preparing scene"), "{text}");
    // The failed SceneScript worker is reaped in the background by design
    // (`SceneLiveWorker::retire`) and may still be a child here.
    assert!(
        shader_children().is_empty(),
        "no shader child after preparation"
    );
}
