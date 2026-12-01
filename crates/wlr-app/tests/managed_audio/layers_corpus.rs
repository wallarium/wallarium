//! Corpus check of the layer-mode decision and of each voice's initial state,
//! from the real scene files: no decoder, no stream, no sound. Steam content is
//! not in the repository, so the test is ignored and reads `WLR_CORPUS_ROOT`
//! (default: the Steam workshop directory of Wallpaper Engine).
use super::{
    super::feeder::{LayerSpec, Mode},
    wants_layers,
};
use std::{collections::BTreeMap, path::PathBuf, sync::atomic::AtomicBool};
use wlr_content::SoundDeferral;

fn load(id: &str) -> Vec<(wlr_content::SoundLayer, wlr_content::SceneSound)> {
    let root = std::env::var_os("WLR_CORPUS_ROOT").map_or_else(
        || {
            let home = std::env::var_os("HOME").expect("HOME");
            PathBuf::from(home).join(".local/share/Steam/steamapps/workshop/content/431960")
        },
        PathBuf::from,
    );
    let resolved = crate::project_selection::resolve(&root.join(id), &BTreeMap::new())
        .unwrap_or_else(|error| panic!("{id}: {error:#}"));
    wlr_content::load_scene_sound_tracks_from_project(
        resolved.base_root(),
        None,
        resolved.project(),
        &AtomicBool::new(false),
    )
    .unwrap_or_else(|error| panic!("{id}: {error:#}"))
}

/// (id, mode, volume, autoplay) of every voice, exactly as the mixer gets it.
fn voices(
    objects: &[(wlr_content::SoundLayer, wlr_content::SceneSound)],
) -> Vec<(u64, Mode, f32, bool)> {
    objects
        .iter()
        .map(|(layer, _)| {
            let spec = LayerSpec::from_layer(layer, Vec::<()>::new());
            (spec.id.0, spec.mode, spec.volume, !spec.start_silent)
        })
        .collect()
}

#[test]
#[ignore = "reads Steam workshop scenes 3047405322 and 2311315748 (WLR_CORPUS_ROOT)"]
fn corpus_script_controlled_scenes_load_into_layer_mode() {
    // 3047405322: a player on another object reaches its tracks through
    // enumerateLayers; its loop track is script-controlled (decision `audio/script-control-whole-scene-scripts`).
    let player = load("3047405322");
    assert!(wants_layers(&player), "3047405322 must use the layer mixer");
    assert_eq!(
        player
            .iter()
            .map(|(layer, _)| (layer.id, layer.deferred))
            .collect::<Vec<_>>(),
        [(7362, Some(SoundDeferral::ScriptControlled))]
    );
    assert_eq!(voices(&player), [(7362, Mode::Loop, 0.3, true)]);

    // 2311315748: four loop tracks, each with its own play/pause/stop
    // script. The model resolves the `bgm` condition (decision `audio/script-disabled-layer-starts-silent`): only
    // 754 starts, the other three are start-silent, so the mixer never
    // plays them at load and no stop command is needed.
    let bgm = load("2311315748");
    assert!(wants_layers(&bgm), "2311315748 must use the layer mixer");
    let ids: Vec<_> = bgm.iter().map(|(layer, _)| layer.id).collect();
    assert_eq!(ids, [754, 300, 469, 531]);
    // Only the active `bgm` track stays script-controlled; the three
    // condition-silenced ones are plain start-silent layers (decision `audio/script-disabled-layer-starts-silent`).
    assert_eq!(
        bgm.iter()
            .map(|(layer, _)| (layer.id, layer.deferred))
            .collect::<Vec<_>>(),
        [
            (754, Some(SoundDeferral::ScriptControlled)),
            (300, None),
            (469, None),
            (531, None)
        ]
    );
    for (id, mode, volume, autoplay) in voices(&bgm) {
        assert_eq!(mode, Mode::Loop, "{id}");
        assert_eq!(autoplay, id == 754, "{id}: only the bgm track starts");
        assert!((0. ..=4.).contains(&volume), "{id}: {volume}");
    }
    // Every layer keeps its one track: nothing is dropped on the way.
    assert!(bgm.iter().all(|(_, sound)| sound.assets.len() == 1));
    eprintln!("3047405322 voices {:?}", voices(&player));
    eprintln!("2311315748 voices {:?}", voices(&bgm));
}
