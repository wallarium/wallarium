//! Every monitor goes away and comes back: whatever was asked for in between
//! shows again without another command.
use super::*;
use crate::manager_runtime::output_registry::server_tests::played::report;
use wlr_platform::{OutputDescription, OutputTransform, ScaleSource, WatchedOutputs};

fn monitor(name: &str) -> OutputDescription {
    OutputDescription {
        name: name.to_owned(),
        description: None,
        make: None,
        model: None,
        logical: None,
        physical: None,
        scale: 1.0,
        scale_source: ScaleSource::Integer,
        refresh_mhz: None,
        transform: OutputTransform::Normal,
    }
}

fn watch(world: &mut World, connected: &[&str]) {
    let connected = connected.iter().map(|name| monitor(name)).collect();
    report(world.server(), WatchedOutputs::Connected(connected));
}

/// `watched`: the manager has a live watch of the monitors.
fn all_go_and_come_back(watched: bool) {
    let mut dark = Vec::new();
    for restart in [false, true] {
        for change in [false, true] {
            let what = format!("restart={restart} change={change}");
            let mut world = World::new();
            let [first, second] = world.good.clone();
            if watched {
                watch(&mut world, &OUTPUTS);
            }
            world.assign(&first, &OUTPUTS).unwrap();
            world.settle(&what);
            for name in OUTPUTS {
                world.unplug(name);
            }
            if watched {
                watch(&mut world, &[]);
            }
            world.settle(&what);
            if restart {
                world.stop(&OUTPUTS).unwrap();
                world.settle(&what);
                world.start().unwrap();
            }
            let wanted = if change { &second } else { &first };
            if change {
                world.assign(&second, &OUTPUTS).unwrap();
            }
            world.settle(&what);
            for name in OUTPUTS {
                world.plug(name);
            }
            if watched {
                watch(&mut world, &OUTPUTS);
            }
            world.settle_past_backoff(&what);
            for name in OUTPUTS {
                if world.shows(name) != Some(wanted.project.as_path()) {
                    let server = world.server();
                    dark.push(format!(
                        "{what} {name}: {:?} launches {:?}",
                        server.state.outputs[name].connection,
                        server.launches()
                    ));
                }
            }
        }
    }
    assert!(dark.is_empty(), "{}", dark.join("\n"));
}

#[test]
fn monitors_the_watch_sees_again_show_their_wallpapers() {
    all_go_and_come_back(true);
}

#[test]
fn monitors_that_come_back_without_a_watch_show_their_wallpapers() {
    all_go_and_come_back(false);
}

/// The wallpapers were stopped while the monitors were away, so no process is
/// left that could tell of the return: the watch does.
#[test]
fn monitors_that_came_back_while_stopped_show_after_a_start() {
    for stopped in [&OUTPUTS[..], &["A", "B"]] {
        let what = format!("stopped={stopped:?}");
        let mut world = World::new();
        let [first, _] = world.good.clone();
        watch(&mut world, &OUTPUTS);
        world.assign(&first, &OUTPUTS).unwrap();
        world.settle(&what);
        for name in OUTPUTS {
            world.unplug(name);
        }
        watch(&mut world, &[]);
        world.settle(&what);
        world.stop(stopped).unwrap();
        world.settle(&what);
        for name in OUTPUTS {
            world.plug(name);
        }
        watch(&mut world, &OUTPUTS);
        world.start().unwrap();
        world.settle_past_backoff(&what);
        for name in OUTPUTS {
            let shown = world.shows(name) == Some(first.project.as_path());
            let launches = world.fixture.server.launches();
            assert!(shown, "{what}: {name} is dark, launches {launches:?}");
        }
    }
}
