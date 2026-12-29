//! The place of the wallpaper in the background layer.
use super::*;

fn surface(namespace: &str, area: Option<Rect>) -> LayerSurface {
    LayerSurface {
        namespace: namespace.to_owned(),
        area,
    }
}

fn covered(by: &str) -> LayerPlace {
    LayerPlace::Covered { by: by.to_owned() }
}

const SCREEN: Option<Rect> = Some((1920., 0., 3840., 1080.));

#[test]
fn a_whole_background_above_the_wallpaper_covers_it() {
    let own = surface("wallarium", SCREEN);
    let shell = surface("omarchy-background", SCREEN);
    assert_eq!(LayerPlace::of(&[]), LayerPlace::Absent);
    assert_eq!(
        LayerPlace::of(std::slice::from_ref(&shell)),
        LayerPlace::Absent
    );
    assert_eq!(
        LayerPlace::of(&[shell.clone(), own.clone()]),
        LayerPlace::OnTop
    );
    assert_eq!(
        LayerPlace::of(&[own.clone(), shell.clone()]),
        covered("omarchy-background")
    );
    // Its own input surface is above it by design, and is covered with it.
    let input = surface("wallarium-input", SCREEN);
    assert_eq!(
        LayerPlace::of(&[own.clone(), input.clone()]),
        LayerPlace::OnTop
    );
    assert_eq!(
        LayerPlace::of(&[own.clone(), shell.clone(), input]),
        covered("omarchy-background")
    );
    // The next wallpaper is above the one it replaces: neither has to move.
    assert_eq!(
        LayerPlace::of(&[own.clone(), shell, own]),
        LayerPlace::OnTop
    );
}

#[test]
fn a_surface_on_a_part_of_the_screen_is_no_background() {
    let own = surface("wallarium", SCREEN);
    let widget = surface("clock", Some((2000., 100., 2400., 300.)));
    assert_eq!(LayerPlace::of(&[own.clone(), widget]), LayerPlace::OnTop);
    // niri does not tell sizes: whatever is there counts.
    assert_eq!(
        LayerPlace::of(&[surface("wallarium", None), surface("clock", None)]),
        covered("clock")
    );
}

#[test]
fn only_hyprland_and_niri_tell_about_layers() {
    let path = PathBuf::from("/run/user/1000/socket");
    assert_eq!(
        LayerEndpoint::of(&LayoutEndpoint::Niri(path.clone())),
        Some(LayerEndpoint::Niri(path.clone()))
    );
    assert_eq!(
        LayerEndpoint::of(&LayoutEndpoint::Snapshot(Adapter::Hyprland(path.clone()))),
        Some(LayerEndpoint::Hyprland(path.clone()))
    );
    assert_eq!(
        LayerEndpoint::of(&LayoutEndpoint::Snapshot(Adapter::Sway(path))),
        None
    );
}
