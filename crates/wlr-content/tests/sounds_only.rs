use std::collections::BTreeMap;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Value, json};
use wlr_content::{
    ContentError, Limits, OwnedMediaRange, SoundDeferral, SoundLayer, SoundPlaybackMode,
    load_project, load_scene_sound_layers_from_project, load_scene_sounds,
    load_scene_sounds_from_project, resolve_project,
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-sounds-only-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        let fixture = Self(root);
        fixture.json("project.json", &json!({"type":"scene","file":"scene.json"}));
        fixture.scene(json!([]));
        fixture
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn json(&self, name: &str, value: &Value) {
        self.write(name, &serde_json::to_vec(value).unwrap());
    }

    fn scene(&self, objects: Value) {
        // Deliberately no projection: sound preparation has no visual dependency.
        self.json("scene.json", &json!({"objects":objects}));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn package(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&8u32.to_le_bytes());
    bytes.extend_from_slice(b"PKGV0003");
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&u32::try_from(name.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

// Tiny fixture payloads only: large sparse controls below never materialize a Vec.
fn tiny_payload(source: &OwnedMediaRange) -> Vec<u8> {
    assert!(source.len() <= 64 << 10);
    source.verify_unchanged().unwrap();
    let mut bytes = vec![0; usize::try_from(source.len()).unwrap()];
    let mut offset = 0;
    while offset < bytes.len() {
        let read = source.read_at(offset as u64, &mut bytes[offset..]).unwrap();
        assert!(read > 0);
        offset += read;
    }
    assert_eq!(source.read_at(source.len(), &mut [0]).unwrap(), 0);
    source.verify_unchanged().unwrap();
    bytes
}

#[test]
fn type_and_precancel_checks_precede_poisoned_assets() {
    let fixture = Fixture::new();
    fixture.write("scene.pkg", b"not a package");
    for kind in ["video", "web"] {
        fixture.json("project.json", &json!({"type":kind,"file":"missing"}));
        let metadata = load_project(fixture.path()).unwrap();
        assert!(matches!(
            load_scene_sounds_from_project(
                fixture.path(), Some(&fixture.path().join("missing-shared")),
                &metadata, &AtomicBool::new(false)
            ),
            Err(ContentError::Unsupported { asset, .. }) if asset == "project.json"
        ));
        assert!(matches!(
            load_scene_sounds(fixture.path(), None),
            Err(ContentError::Unsupported { .. })
        ));
    }
    fixture.json("project.json", &json!({"type":"scene","file":"scene.json"}));
    let metadata = load_project(fixture.path()).unwrap();
    assert!(matches!(
        load_scene_sounds_from_project(
            fixture.path(), Some(&fixture.path().join("missing-shared")),
            &metadata, &AtomicBool::new(true)
        ),
        Err(ContentError::Cancelled { asset }) if asset == "scene.json"
    ));
}

#[test]
fn visual_objects_scripts_and_hybrid_dispatch_never_load_visual_dependencies() {
    let fixture = Fixture::new();
    fixture.write("tone.bin", b"original encoded audio");
    let script =
        json!({"script":"export function update(){throw new Error('never run');}","value":true});
    fixture.json("scene.json", &json!({
        "general":{"cameraparallax":true,"bloom":script,"orthogonalprojection":"invalid"},
        "objects":[
            {"image":"missing-model","visible":script,"effects":[{"file":"missing-shader"}],"sound":["missing-hybrid"]},
            {"text":"missing-font","visible":script,"sound":["missing-hybrid"]},
            {"particle":"missing-particle","visible":script,"sound":["missing-hybrid"]},
            {"unknown":"ignored visual capability","visible":script},
            {"sound":["missing-hidden"],"visible":false,"volume":script},
            {"sound":["tone.bin"],"playbackmode":"loop","volume":0.25,"mintime":1,"maxtime":5,"startsilent":true}
        ]
    }));
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    assert_eq!(sounds.len(), 1);
    let sound = &sounds[0];
    assert_eq!(
        tiny_payload(&sound.assets[0].source),
        b"original encoded audio"
    );
    assert_eq!(sound.playback_mode, SoundPlaybackMode::Loop);
    assert_eq!(sound.volume, 0.25);
    assert!(sound.start_silent);
    assert_eq!((sound.min_time, sound.max_time), (1., 5.));
    fixture.scene(json!([]));
    assert!(load_scene_sounds(fixture.path(), None).unwrap().is_empty());
}

#[test]
fn effective_preset_visibility_and_volume_use_the_retained_metadata() {
    let base = Fixture::new();
    let preset = Fixture::new();
    base.json(
        "project.json",
        &json!({
            "type":"scene","file":"scene.json",
            "general":{"properties":{"audible":{"value":false},"gain":{"value":1.0}}}
        }),
    );
    base.write("tone.bin", b"preset audio");
    base.scene(json!([{"sound":["tone.bin"],"visible":{"user":"audible","value":false},"volume":{"user":"gain","value":1}}]));
    preset.json(
        "project.json",
        &json!({"dependency":"base","preset":{"audible":true,"gain":0.375}}),
    );
    let resolved = resolve_project(
        preset.path(),
        &BTreeMap::from([("base".into(), base.path().to_owned())]),
    )
    .unwrap();
    // A subsequent on-disk dispatch/property mutation must not replace the snapshot.
    base.json("project.json", &json!({"type":"web","file":"missing"}));
    let sounds = load_scene_sounds_from_project(
        resolved.base_root(),
        None,
        resolved.project(),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(sounds.len(), 1);
    assert_eq!(sounds[0].volume, 0.375);
    assert_eq!(tiny_payload(&sounds[0].assets[0].source), b"preset audio");
}

#[test]
fn sound_asset_namespace_precedence_is_loose_then_package_then_shared() {
    let fixture = Fixture::new();
    let shared = Fixture::new();
    fixture.scene(json!([{"sound":["tone.bin"]}]));
    fixture.write("scene.pkg", &package("tone.bin", b"package audio"));
    shared.write("tone.bin", b"shared audio");
    fixture.write("tone.bin", b"loose audio");
    let load = || {
        let asset = load_scene_sounds(fixture.path(), Some(shared.path()))
            .unwrap()
            .remove(0)
            .assets
            .remove(0);
        tiny_payload(&asset.source)
    };
    assert_eq!(load(), b"loose audio");
    std::fs::remove_file(fixture.path().join("tone.bin")).unwrap();
    assert_eq!(load(), b"package audio");
    std::fs::remove_file(fixture.path().join("scene.pkg")).unwrap();
    assert_eq!(load(), b"shared audio");
}

#[test]
fn random_mode_keeps_every_track_in_order_with_its_delay_bounds() {
    let fixture = Fixture::new();
    fixture.write("a.bin", b"first");
    fixture.write("b.bin", b"second");
    fixture.write("c.bin", b"third");
    fixture.scene(json!([
        {"sound":["a.bin","b.bin","c.bin"],"playbackmode":"random","mintime":1,"maxtime":5,"volume":0.5}
    ]));
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    assert_eq!(sounds.len(), 1);
    let sound = &sounds[0];
    assert_eq!(sound.playback_mode, SoundPlaybackMode::Random);
    assert_eq!((sound.min_time, sound.max_time), (1., 5.));
    let payloads: Vec<_> = sound
        .assets
        .iter()
        .map(|asset| tiny_payload(&asset.source))
        .collect();
    assert_eq!(payloads, [&b"first"[..], b"second", b"third"]);
    // A missing track is skipped like any missing sound; the rest still play.
    fixture.scene(json!([
        {"sound":["a.bin","absent.bin"],"playbackmode":"random"}
    ]));
    assert_eq!(
        load_scene_sounds(fixture.path(), None).unwrap()[0]
            .assets
            .len(),
        1
    );
}

#[test]
fn sound_scripts_malformed_fields_and_count_limits_remain_explicit_errors() {
    let fixture = Fixture::new();
    fixture.write("tone.bin", b"audio");
    for object in [
        json!({"sound":["tone.bin"],"visible":{"script":"export function update(){return true}","value":true}}),
        json!({"sound":["tone.bin"],"volume":-1}),
        json!({"sound":["tone.bin"],"volume":{"script":"export function update(){return 1}","value":5}}),
        json!({"sound":["tone.bin"],"playbackmode":17}),
        json!({"sound":["tone.bin"],"playbackmode":"shuffle"}),
        json!({"sound":["tone.bin"],"mintime":2,"maxtime":1}),
        json!({"sound":["tone.bin"],"maxtime":86401}),
        json!({"sound":[false]}),
    ] {
        fixture.scene(json!([object]));
        assert!(load_scene_sounds(fixture.path(), None).is_err());
    }
    fixture.scene(json!(vec![json!({"sound":["tone.bin"]}); 8]));
    assert_eq!(load_scene_sounds(fixture.path(), None).unwrap().len(), 8);
    fixture.scene(json!(vec![json!({"sound":["tone.bin"]}); 9]));
    assert!(
        matches!(load_scene_sounds(fixture.path(), None), Err(ContentError::Invalid { reason, .. }) if reason == "more than eight authored audio streams")
    );
    fixture.scene(json!(vec![json!({}); 4097]));
    assert!(
        matches!(load_scene_sounds(fixture.path(), None), Err(ContentError::Invalid { reason, .. }) if reason == "more than 4096 objects")
    );
}

#[test]
fn sound_paths_symlinks_and_sparse_overbudget_assets_are_rejected_before_read() {
    let fixture = Fixture::new();
    fixture.write("tone.bin", b"audio");
    std::os::unix::fs::symlink("tone.bin", fixture.path().join("link.bin")).unwrap();
    let large = std::fs::File::create(fixture.path().join("large.bin")).unwrap();
    large.set_len((128 << 20) + 1).unwrap();
    for path in ["../escape", "/absolute", "link.bin", "large.bin"] {
        fixture.scene(json!([{"sound":[path]}]));
        assert!(load_scene_sounds(fixture.path(), None).is_err(), "{path}");
    }
}

#[test]
fn missing_sound_asset_is_skipped_with_a_warning() {
    let fixture = Fixture::new();
    fixture.write("tone.bin", b"audio");
    fixture.scene(json!([
        {"sound":["sounds/absent.mp3"],"playbackmode":"loop"},
        {"sound":["tone.bin"]}
    ]));
    let (sounds, warnings) =
        wlr_content::collect_warnings(|| load_scene_sounds(fixture.path(), None));
    let sounds = sounds.unwrap();
    assert_eq!(sounds.len(), 1, "only the present sound remains");
    assert_eq!(sounds[0].assets[0].name, "tone.bin");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].asset, "sounds/absent.mp3");
    // Absence is the only softened case: unsafe paths stay errors.
    fixture.scene(json!([{"sound":["../absent.mp3"]}]));
    assert!(load_scene_sounds(fixture.path(), None).is_err());
}

// Metadata-only admission controls use holes, not large authored payload copies.
fn sparse_audio(fixture: &Fixture, name: &str, len: u64) {
    let file = std::fs::File::create(fixture.path().join(name)).unwrap();
    file.set_len(len).unwrap();
    if len != 0 {
        assert_eq!(file.write_at(&[0x41], 0).unwrap(), 1);
        assert_eq!(file.write_at(&[0x5a], len - 1).unwrap(), 1);
    }
}

fn sparse_audio_package(fixture: &Fixture, len: u32) {
    let mut header = package("large.bin", &[]);
    let end = header.len();
    header[end - 4..].copy_from_slice(&len.to_le_bytes());
    fixture.write("scene.pkg", &header);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(fixture.path().join("scene.pkg"))
        .unwrap();
    file.set_len(header.len() as u64 + u64::from(len)).unwrap();
    assert_eq!(file.write_at(&[0x41], header.len() as u64).unwrap(), 1);
    assert_eq!(
        file.write_at(&[0x5a], header.len() as u64 + u64::from(len) - 1)
            .unwrap(),
        1
    );
}

fn audio_scene(fixture: &Fixture, mut objects: Value) {
    // Full Scene loading still requires a supported visible visual object.
    // The sounds-only entrypoint ignores this ordinary first-party image.
    fixture.json(
        "models/image.json",
        &json!({"material":"materials/image.json"}),
    );
    fixture.json(
        "materials/image.json",
        &json!({"passes":[{
            "shader":"genericimage2","blending":"translucent","textures":["image"]
        }]}),
    );
    fixture.write(
        "shaders/genericimage2.vert",
        include_bytes!("../src/shader/reference/genericimage2.vert"),
    );
    fixture.write(
        "shaders/genericimage2.frag",
        include_bytes!("../src/shader/reference/genericimage2.frag"),
    );
    let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
    for n in [0u32, 2, 2, 2, 2, 2, 0] {
        texture.extend_from_slice(&n.to_le_bytes());
    }
    texture.extend_from_slice(b"TEXB0001\0");
    for n in [1u32, 1, 2, 2, 16] {
        texture.extend_from_slice(&n.to_le_bytes());
    }
    texture.extend_from_slice(&[11, 22, 33, 255].repeat(4));
    fixture.write("materials/image.tex", &texture);
    objects
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"image":"models/image.json","size":[2,2]}));
    fixture.json(
        "scene.json",
        &json!({
            "general":{"orthogonalprojection":{"width":32,"height":16}},
            "objects":objects
        }),
    );
}

fn assert_sparse_edges(source: &OwnedMediaRange, len: u64) {
    assert_eq!(source.len(), len);
    assert!(!source.is_empty());
    let mut byte = [0];
    assert_eq!(source.read_at(0, &mut byte).unwrap(), 1);
    assert_eq!(byte, [0x41]);
    assert_eq!(source.read_at(len - 1, &mut byte).unwrap(), 1);
    assert_eq!(byte, [0x5a]);
    assert_eq!(source.read_at(len, &mut byte).unwrap(), 0);
    source.verify_unchanged().unwrap();
}

#[test]
fn audio_source_boundary_uses_owned_package_range_for_both_scene_entrypoints() {
    let fixture = Fixture::new();
    sparse_audio_package(&fixture, 128 << 20);
    audio_scene(
        &fixture,
        json!([{"sound":["large.bin"],"startsilent":true,"volume":0.375}]),
    );
    // Resolving a 128MiB hole cannot require an encoded Vec under the 64MiB
    // generic cap; only the two selected marker bytes are read by this test.
    assert_eq!(Limits::default().asset_bytes, 64 << 20);
    assert_eq!(Limits::default().json_bytes, 4 << 20);
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    let scene = wlr_content::load_scene(fixture.path(), None).unwrap();
    for sound in [&sounds[0], &scene.sounds[0]] {
        assert!(sound.start_silent);
        assert_eq!(sound.volume, 0.375);
        assert_eq!(sound.assets[0].name, "large.bin");
        assert_sparse_edges(&sound.assets[0].source, 128 << 20);
    }
    // Exact source maximum is inclusive. The next byte refuses at resolution.
    sparse_audio_package(&fixture, (128 << 20) + 1);
    for error in [
        load_scene_sounds(fixture.path(), None).unwrap_err(),
        wlr_content::load_scene(fixture.path(), None).unwrap_err(),
    ] {
        assert!(
            matches!(error,ContentError::Invalid{ref asset,..} if asset=="large.bin"),
            "{error}"
        );
    }
}

#[test]
fn aggregate_encoded_admission_includes_silent_ranges_and_all_eight_streams() {
    let fixture = Fixture::new();
    sparse_audio(&fixture, "first.bin", 128 << 20);
    sparse_audio(&fixture, "second.bin", 128 << 20);
    sparse_audio(&fixture, "empty.bin", 0);
    sparse_audio(&fixture, "one.bin", 1);
    let mut objects = vec![
        json!({"sound":["first.bin"]}),
        json!({"sound":["second.bin"],"startsilent":true}),
    ];
    objects.extend((0..6).map(|_| json!({"sound":["empty.bin"],"startsilent":true})));
    audio_scene(&fixture, json!(objects));
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    let full = wlr_content::load_scene(fixture.path(), None).unwrap();
    for sounds in [&sounds, &full.sounds] {
        assert_eq!(sounds.len(), 8);
        assert_eq!(
            sounds
                .iter()
                .flat_map(|sound| &sound.assets)
                .map(|asset| asset.source.len())
                .sum::<u64>(),
            256 << 20
        );
        assert!(sounds[1].start_silent);
        assert!(
            sounds[2].assets[0].source.is_empty(),
            "empty metadata still belongs to Video admission"
        );
    }
    // Replace one empty start-silent record with one byte: it must contribute
    // despite not playing automatically, and fail before any payload sampling.
    objects[2] = json!({"sound":["one.bin"],"startsilent":true});
    audio_scene(&fixture, json!(objects));
    for error in [
        load_scene_sounds(fixture.path(), None).unwrap_err(),
        wlr_content::load_scene(fixture.path(), None).unwrap_err(),
    ] {
        assert!(
            matches!(error,ContentError::Invalid{ref asset,ref reason} if asset=="one.bin" && reason=="scene encoded audio exceeds 256 MiB budget"),
            "{error}"
        );
    }
    objects[2] = json!({"sound":["empty.bin"],"startsilent":true});
    objects.push(json!({"sound":["must-not-resolve-ninth"],"startsilent":true}));
    audio_scene(&fixture, json!(objects));
    for error in [
        load_scene_sounds(fixture.path(), None).unwrap_err(),
        wlr_content::load_scene(fixture.path(), None).unwrap_err(),
    ] {
        assert!(
            matches!(error,ContentError::Invalid{ref asset,ref reason} if asset=="scene.json" && reason=="more than eight authored audio streams"),
            "{error}"
        );
    }
}

fn sound_layers(fixture: &Fixture) -> Vec<SoundLayer> {
    let metadata = load_project(fixture.path()).unwrap();
    load_scene_sound_layers_from_project(fixture.path(), None, &metadata, &AtomicBool::new(false))
        .unwrap()
}

#[test]
fn every_visible_sound_object_is_modelled_with_its_id_tracks_and_fields() {
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write("b.mp3", b"b");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"musicvolume":{"type":"slider","value":0.25}}}}"#,
    );
    fixture.scene(json!([
        {"id":3165834,"name":"Rain","sound":["a.mp3"],"playbackmode":"loop","volume":0.8,"mintime":1,"maxtime":5,"startsilent":false},
        {"id":178,"name":"Track :1","sound":["b.mp3"],"playbackmode":"single","startsilent":true,"volume":1.0},
        {"id":9,"sound":["a.mp3"],"visible":false},
        {"id":10,"name":"Shuffle","sound":["a.mp3","b.mp3"],"playbackmode":"random","volume":{"user":"musicvolume","value":0.7}}
    ]));
    let layers = sound_layers(&fixture);
    assert_eq!(
        layers,
        vec![
            SoundLayer {
                id: 3_165_834,
                name: "Rain".into(),
                tracks: vec!["a.mp3".into()],
                mode: SoundPlaybackMode::Loop,
                volume: 0.8,
                start_silent: false,
                min_time: 1.0,
                max_time: 5.0,
                deferred: None,
            },
            SoundLayer {
                id: 178,
                name: "Track :1".into(),
                tracks: vec!["b.mp3".into()],
                mode: SoundPlaybackMode::Single,
                volume: 1.0,
                start_silent: true,
                min_time: 0.0,
                max_time: 0.0,
                deferred: None,
            },
            SoundLayer {
                id: 10,
                name: "Shuffle".into(),
                tracks: vec!["a.mp3".into(), "b.mp3".into()],
                mode: SoundPlaybackMode::Random,
                volume: 0.25,
                start_silent: false,
                min_time: 0.0,
                max_time: 0.0,
                deferred: None,
            },
        ]
    );
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    assert_eq!(
        sounds.iter().map(|sound| sound.id).collect::<Vec<_>>(),
        [3_165_834, 178, 10]
    );
}

#[test]
fn multi_track_loop_and_single_are_modelled_and_left_to_the_actor() {
    // 2889673058 "Music": two tracks in loop mode; 2295239496: four.
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write("b.mp3", b"b");
    for mode in ["loop", "single"] {
        fixture.scene(json!([
            {"id":1,"sound":["a.mp3"],"playbackmode":"loop"},
            {"id":2,"name":"Music","sound":["a.mp3","b.mp3"],"playbackmode":mode}
        ]));
        let (sounds, warnings) =
            wlr_content::collect_warnings(|| load_scene_sounds(fixture.path(), None));
        let sounds = sounds.unwrap();
        assert_eq!(sounds.len(), 1, "{mode}: the playlist is not played");
        assert_eq!(sounds[0].id, 1);
        // The host warns only without an actor (decision `audio/not-implemented-warning-until-actor`).
        assert!(warnings.is_empty(), "{mode}: {warnings:?}");
        let layers = sound_layers(&fixture);
        assert_eq!(layers[1].tracks, ["a.mp3", "b.mp3"]);
        assert_eq!(layers[1].deferred, Some(SoundDeferral::Playlist));
    }
    // A start-silent playlist is not autoplayed anyway: no deferral.
    fixture.scene(json!([
        {"id":2,"sound":["a.mp3","b.mp3"],"playbackmode":"loop","startsilent":true}
    ]));
    let (layers, warnings) = wlr_content::collect_warnings(|| sound_layers(&fixture));
    assert_eq!(layers[0].deferred, None);
    assert!(warnings.is_empty());
}

#[test]
fn a_sound_its_own_script_starts_and_stops_is_left_to_the_script_seam() {
    // Track selection: each looping track keeps playing only while a script
    // property selects it; autoplaying every track would be wrong.
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    let select = "export function update(value) { if (!thisLayer.isPlaying()) thisLayer.play(); return value; }";
    let identity = "export function update(value) { return value; }";
    fixture.scene(json!([
        {"id":41,"sound":["a.mp3"],"playbackmode":"loop","volume":{"script":select,"value":1.0}},
        // 2902940605: an identity script on mintime keeps autoplay.
        {"id":541,"sound":["a.mp3"],"playbackmode":"random","mintime":{"script":identity,"value":1.0},"maxtime":120}
    ]));
    let (sounds, warnings) =
        wlr_content::collect_warnings(|| load_scene_sounds(fixture.path(), None));
    let sounds = sounds.unwrap();
    assert_eq!(sounds.iter().map(|s| s.id).collect::<Vec<_>>(), [541]);
    assert_eq!((sounds[0].min_time, sounds[0].max_time), (1.0, 120.0));
    assert!(warnings.is_empty(), "{warnings:?}");
    let layers = sound_layers(&fixture);
    assert_eq!(layers[0].deferred, Some(SoundDeferral::ScriptControlled));
    assert_eq!(layers[0].volume, 1.0);
    assert_eq!(layers[1].deferred, None);
}

#[test]
fn a_sound_driven_by_name_or_index_from_another_object_is_script_controlled() {
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    let player = "export function cursorClick() { const t = thisScene.getLayer('Track'); \
                  if (!t.isPlaying()) t.play(); thisScene.getLayer(2).stop(); }";
    // A texture animation shares the method names: naming another layer
    // from such a script marks it only when that layer is a sound.
    let animation = "export function init(v) { thisScene.getLayer('Button').origin; \
                     thisLayer.getTextureAnimation().stop(); return v; }";
    fixture.scene(json!([
        {"id":1,"name":"Button","image":"models/b.json","origin":{"script":player,"value":"0 0 0"}},
        {"id":2,"name":"Track","sound":["a.mp3"],"playbackmode":"loop"},
        {"id":3,"name":"Other","sound":["a.mp3"],"playbackmode":"loop"},
        {"id":4,"name":"Ambient","sound":["a.mp3"],"playbackmode":"loop"},
        {"id":5,"name":"Anim","image":"models/b.json","origin":{"script":animation,"value":"0 0 0"}}
    ]));
    let (layers, warnings) = wlr_content::collect_warnings(|| sound_layers(&fixture));
    let deferred: Vec<_> = layers.iter().map(|l| (l.id, l.deferred)).collect();
    assert_eq!(
        deferred,
        [
            (2, Some(SoundDeferral::ScriptControlled)),
            (3, Some(SoundDeferral::ScriptControlled)),
            (4, None),
        ]
    );
    assert!(warnings.is_empty(), "{warnings:?}");
}

#[test]
fn layers_reached_dynamically_mark_every_sound_with_a_warning() {
    // 3047405322/2866203962: the player collects its tracks with
    // enumerateLayers and plays them; its loop track is not autoplayed.
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    let player = "let songs = []; export function init(v) { thisScene.enumerateLayers()\
                  .forEach(l => { if (l.name.includes('.mp3')) songs.push(l); }); return v; } \
                  export function update(v) { if (!songs[0].isPlaying()) songs[0].play(); return v; }";
    let computed =
        "export function update(v) { thisScene.getLayer(shared.name).stop(); return v; }";
    for script in [player, computed] {
        fixture.scene(json!([
            {"id":1,"name":"Player","image":"models/b.json","origin":{"script":script,"value":"0 0 0"}},
            {"id":2,"name":"storm.mp3","sound":["a.mp3"],"playbackmode":"loop"},
            {"id":3,"name":"silent.mp3","sound":["a.mp3"],"startsilent":true}
        ]));
        let (layers, warnings) = wlr_content::collect_warnings(|| sound_layers(&fixture));
        assert_eq!(layers[0].deferred, Some(SoundDeferral::ScriptControlled));
        // Start-silent layers are never autoplayed: nothing to defer.
        assert_eq!(layers[1].deferred, None);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].message.contains("dynamically"));
    }
}

#[test]
fn conditional_user_bindings_follow_the_property_value() {
    // `{"user":{"name":"bgm","condition":"<n>"}}` is true while the combo
    // `bgm` has value n; the cached `value` is ignored.
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "bgm":{"type":"combo","value":"1","options":[{"label":"A","value":"0"},{"label":"B","value":"1"}]},
            "count":{"type":"slider","value":2,"min":0,"max":4},"flag":{"type":"bool","value":false}}}}"#,
    );
    let visible = |name: &str, condition: &str| json!({"user":{"name":name,"condition":condition},"value":true});
    fixture.scene(json!([
        {"id":1,"sound":["a.mp3"],"visible":visible("bgm","0")},
        {"id":2,"sound":["a.mp3"],"visible":visible("bgm","1")},
        {"id":3,"sound":["a.mp3"],"visible":visible("count","2")},
        {"id":4,"sound":["a.mp3"],"visible":visible("flag","true")},
        {"id":5,"sound":["a.mp3"],"visible":visible("flag","false")}
    ]));
    let ids: Vec<u64> = sound_layers(&fixture).iter().map(|l| l.id).collect();
    assert_eq!(ids, [2, 3, 5]);
    // An undeclared property keeps the cached value, with a warning.
    fixture.scene(json!([{"id":6,"sound":["a.mp3"],"visible":visible("missing","0")}]));
    let (layers, warnings) = wlr_content::collect_warnings(|| sound_layers(&fixture));
    assert_eq!(layers.len(), 1);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
}

#[test]
fn tracks_switched_off_by_a_conditional_script_property_start_silent() {
    // Four looping tracks, each with a `volume` script whose `selected`
    // property is bound to the combo `soundtrack` with its own condition.
    // Only the selected track may start at load (decision `audio/script-disabled-layer-starts-silent`).
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "soundtrack":{"type":"combo","value":"0","options":[{"label":"Track Alpha","value":"0"},
                {"label":"Track Beta","value":"1"},{"label":"Track Gamma","value":"2"},
                {"label":"Track Delta","value":"3"}]}}}}"#,
    );
    let select = "'use strict';\
        export var scriptProperties = createScriptProperties()\
            .addCheckbox({ name: 'selected', value: false })\
            .addCheckbox({ name: 'pauseInstead', value: false }).finish();\
        export function update(value) {\
            const wanted = scriptProperties.selected;\
            if (wanted === thisLayer.isPlaying()) return value;\
            if (wanted) thisLayer.play();\
            else if (scriptProperties.pauseInstead) thisLayer.pause();\
            else thisLayer.stop();\
            return value;\
        }";
    let track = |id: u64, condition: &str| {
        json!({"id":id,"sound":["a.mp3"],"playbackmode":"loop","startsilent":false,
            "volume":{"script":select,"value":1.0,"scriptproperties":{
                "pauseInstead":false,
                "selected":{"user":{"condition":condition,"name":"soundtrack"},"value":true}}}})
    };
    fixture.scene(json!([
        track(41, "0"),
        track(17, "1"),
        track(63, "2"),
        track(28, "3")
    ]));
    let layers = sound_layers(&fixture);
    let silent: Vec<_> = layers.iter().map(|l| (l.id, l.start_silent)).collect();
    assert_eq!(silent, [(41, false), (17, true), (63, true), (28, true)]);
    // The selected track is the only one the script still controls at load.
    let deferred: Vec<_> = layers.iter().map(|l| l.deferred).collect();
    assert_eq!(
        deferred,
        [Some(SoundDeferral::ScriptControlled), None, None, None]
    );
    let sounds = load_scene_sounds(fixture.path(), None).unwrap();
    assert!(
        sounds.iter().all(|s| s.start_silent),
        "41 is left to the seam"
    );
}

#[test]
fn nested_false_sound_gate_starts_silent() {
    use wlr_content::SceneScriptPlan;
    use wlr_script_protocol::SoundPlayState;

    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{
            "selected":{"type":"bool","value":false},
            "enabled":{"type":"bool","value":true}
        }}}"#,
    );
    let track = |id, key| {
        json!({"id":id,"sound":["a.mp3"],"playbackmode":"loop","volume":{
            "value":1.0,
            "script":"export function update(value) { if (!scriptProperties.play) thisLayer.stop(); return value; }",
            "scriptproperties":{"play":{"user":key,"value":{
                "user":{"name":"selected","condition":true},"value":true
            }}}
        }})
    };
    fixture.scene(json!([track(1, "missing"), track(2, "enabled")]));
    let layers = sound_layers(&fixture);
    assert!(layers[0].start_silent);
    assert!(!layers[1].start_silent);

    let resolved = resolve_project(fixture.path(), &BTreeMap::new()).unwrap();
    let plan = SceneScriptPlan::read(&resolved, None).unwrap().unwrap();
    let setup = plan.setup(0);
    assert_eq!(
        setup.layers[0].sound.as_ref().unwrap().state,
        SoundPlayState::Stopped
    );
    assert_eq!(
        setup.layers[1].sound.as_ref().unwrap().state,
        SoundPlayState::Playing
    );
}

/// Decision `scene/one-rule-of-object-presence`: a sound is shown under the rule of the scene loader.
#[test]
fn a_sound_with_a_hidden_ancestor_does_not_exist() {
    let fixture = Fixture::new();
    fixture.write("a.mp3", b"a");
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"player":{"type":"bool","value":false}}}}"#,
    );
    let script = |value| json!({"script":"export function update(v){return v}","value":value});
    let sound = |id: u64, parent: u64| json!({"id":id,"parent":parent,"sound":["a.mp3"]});
    fixture.scene(json!([
        {"id":1,"image":"missing-model","visible":{"user":"player","value":true}},
        {"id":2,"parent":1,"image":"missing-model"},
        {"id":3,"image":"missing-model"},
        // What a script starts from.
        {"id":4,"image":"missing-model","visible":script(false)},
        {"id":5,"image":"missing-model","visible":script(true)},
        sound(11, 1), sound(12, 2), sound(13, 3), sound(14, 4), sound(15, 5),
        {"id":16,"sound":["a.mp3"]}
    ]));
    let ids: Vec<_> = sound_layers(&fixture)
        .iter()
        .map(|layer| layer.id)
        .collect();
    assert_eq!(ids, [13, 15, 16]);
}
