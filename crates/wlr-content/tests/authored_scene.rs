//! CPU-only scene consumer exercises the real owned compiler executable.
#[path = "support/shader_host.rs"]
mod shader_host;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse},
    with_scene_shader_prefetch_budget, with_scene_shader_prefetch_threads,
    worker::{ShaderCompileHost, ShaderHostError},
};
use wlr_content::{ContentError, ImageEffect, SceneLoadOptions};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-authored-scene-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for directory in ["shaders", "materials", "models"] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        let fixture = Self(root);
        fixture.write(
            "project.json",
            br#"{"type":"scene","title":"Original CPU material","file":"scene.json"}"#,
        );
        fixture.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source.json","size":"2 2","effects":[{"file":"original-effect.json","passes":[{"constantshadervalues":{"exact_gain":0.7}}]}]}]}"#);
        fixture.write(
            "models/source.json",
            br#"{"material":"materials/source.json"}"#,
        );
        fixture.write(
            "materials/source.json",
            br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#,
        );
        fixture.write(
            "shaders/genericimage2.vert",
            include_bytes!("../src/shader/reference/genericimage2.vert"),
        );
        fixture.write(
            "shaders/genericimage2.frag",
            include_bytes!("../src/shader/reference/genericimage2.frag"),
        );
        fixture.write(
            "original-effect.json",
            br#"{"passes":[{"material":"materials/original.json"}]}"#,
        );
        fixture.write(
            "materials/original.json",
            br#"{"passes":[{"shader":"original-copper","textures":[null,"original-mask"]}]}"#,
        );
        fixture.write("shaders/original-copper.vert",b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
        fixture.write("shaders/original-copper.frag",b"uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture1; // {\"default\":\"../unused-overridden-default\"}\n#if 0\nuniform sampler2D g_Texture7; // {\"default\":\"../unused-invalid-default\"}\n#endif\nuniform float g_Time;\nuniform float gain; // {\"material\":\"exact_gain\",\"default\":0.2}\nvarying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*gain*texSample2D(g_Texture1,uv).r+vec4(g_Time*0.001,0.0,0.0,0.0);}");
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for n in [0u32, 2, 2, 2, 2, 2, 0] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for n in [1u32, 1, 2, 2, 16] {
            texture.extend_from_slice(&n.to_le_bytes());
        }
        texture.extend_from_slice(&[
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
        ]);
        fixture.write("materials/source.tex", &texture);
        fixture.write("materials/original-mask.tex", &texture);
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn embedded_tex(png: &[u8], compressed: bool) -> Vec<u8> {
    let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [0u32, 2, 2, 2, 2, 2, 0] {
        tex.extend_from_slice(&word.to_le_bytes());
    }
    tex.extend_from_slice(b"TEXB0003\0");
    let payload = if compressed {
        lz4_flex::block::compress(png)
    } else {
        png.to_vec()
    };
    for word in [
        1u32,
        13,
        1,
        2,
        2,
        u32::from(compressed),
        png.len() as u32,
        payload.len() as u32,
    ] {
        tex.extend_from_slice(&word.to_le_bytes());
    }
    tex.extend_from_slice(&payload);
    tex
}

fn png(channel: u8) -> Vec<u8> {
    let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([channel, 4, 8, 255]));
    let mut encoded = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut encoded, image::ImageFormat::Png)
        .unwrap();
    encoded.into_inner()
}

fn embedded_layer(fixture: &Fixture, name: &str) -> Value {
    let model = format!("models/{name}.json");
    let material = format!("materials/{name}.json");
    fixture.write(
        &model,
        &serde_json::to_vec(&json!({"material": material})).unwrap(),
    );
    fixture.write(
        &material,
        &serde_json::to_vec(&json!({
            "passes": [{"shader": "genericimage2", "textures": [name]}]
        }))
        .unwrap(),
    );
    json!({"image": model, "size": "2 2"})
}

const POOL_THREADS: usize = 4;

#[derive(Default)]
struct PrefetchFixtureHost {
    wait_for_markers: bool,
    markers: Mutex<usize>,
    reached: Condvar,
    compiles: AtomicUsize,
}

impl PrefetchFixtureHost {
    fn marker_barrier(&self, arriving: bool, deadline: Instant) {
        let mut count = self.markers.lock().expect("fixture marker count poisoned");
        if arriving {
            *count += 1;
            self.reached.notify_all();
        }
        let (count, _) = self
            .reached
            .wait_timeout_while(
                count,
                deadline.saturating_duration_since(Instant::now()),
                |count| *count < POOL_THREADS,
            )
            .expect("fixture marker count poisoned while waiting");
        assert_eq!(*count, POOL_THREADS, "each worker must reach a marker");
    }
}

impl ShaderCompileHost for PrefetchFixtureHost {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        match request {
            CompileRequest::Prepare(source)
                if self.wait_for_markers
                    && source.label.starts_with("texture-marker-")
                    && shader_host::is_prefetch_thread() =>
            {
                self.marker_barrier(true, deadline);
            }
            CompileRequest::Compile { .. }
                if self.compiles.fetch_add(1, Relaxed) == 0 && self.wait_for_markers =>
            {
                self.marker_barrier(false, deadline);
            }
            _ => {}
        }
        let mut response = shader_host::InProcess.transact(request, deadline, cancel)?;
        if let CompileResponse::Compiled(Ok(program)) = &mut response {
            program.elapsed_micros = 0;
        }
        Ok(response)
    }
}

fn load_prefetch_fixture(
    fixture: &Fixture,
    threads: usize,
    host: &(dyn ShaderCompileHost + Sync),
) -> (Result<wlr_content::Scene, ContentError>, usize) {
    // Tests that assert texture hits must have the process-wide decode slots to themselves.
    static LOAD: Mutex<()> = Mutex::new(());
    let _load = LOAD.lock().expect("fixture load lock poisoned");
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: host,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    wlr_content::with_scene_texture_prefetch_hits(|| {
        with_scene_shader_prefetch_threads(threads, || {
            wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
        })
    })
}

fn fixture_scene(fixture: &Fixture) -> Value {
    serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap()
}

fn write_texture_prefetch_scene(fixture: &Fixture, mut scene: Value) {
    // A marker holds each worker after the texture jobs. The first layer's
    // Compile waits here before the loader reaches any of the embedded TEX.
    for index in 0..POOL_THREADS {
        let file = format!("texture-marker-{index}.json");
        fixture.write(
            &file,
            br#"{"passes":[{"material":"materials/original.json"}]}"#,
        );
        scene["objects"].as_array_mut().unwrap().push(json!({
            "image": "models/source.json", "size": "2 2",
            "effects": [{"file":file,"passes":[{}]}]
        }));
    }
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
}

fn source_copy(scene: &wlr_content::Scene) -> &wlr_content::SourceCopy {
    let wlr_content::ImageSource::TextureWithInfo { copy, .. } = &scene.images[0].source else {
        panic!("the layer source owns its copy metadata")
    };
    copy
}

#[test]
fn embedded_mip_zero_prefetch_preserves_scene_and_serves_layers_and_effects() {
    let fixture = Fixture::new();
    let mut scene = fixture_scene(&fixture);
    let mut layer = embedded_layer(&fixture, "embedded-source");
    layer["effects"] = json!([
        {"file":"embedded-effect.json","passes":[{}]},
        {"file":"original-effect.json","passes":[{"textures":[null,"embedded-mask"]}]}
    ]);
    scene["objects"].as_array_mut().unwrap().push(layer);
    fixture.write(
        "embedded-effect.json",
        br#"{"passes":[{"material":"materials/embedded-effect.json"}]}"#,
    );
    fixture.write(
        "materials/embedded-effect.json",
        br#"{"passes":[{"shader":"original-copper","textures":[null,"embedded-default"]}]}"#,
    );
    fixture.write(
        "materials/embedded-source.tex",
        &embedded_tex(&png(55), false),
    );
    fixture.write(
        "materials/embedded-default.tex",
        &embedded_tex(&png(78), false),
    );
    fixture.write("materials/embedded-mask.tex", &embedded_tex(&png(91), true));
    write_texture_prefetch_scene(&fixture, scene);

    let (one, _) = load_prefetch_fixture(&fixture, 1, &PrefetchFixtureHost::default());
    let host = PrefetchFixtureHost {
        wait_for_markers: true,
        ..Default::default()
    };
    let (four, hits) = load_prefetch_fixture(&fixture, POOL_THREADS, &host);
    assert_eq!(
        format!("{:?}", one.unwrap()),
        format!("{:?}", four.unwrap())
    );
    assert_eq!(
        hits, 3,
        "base, material and instance TEX mips should be prefetched"
    );
}

#[test]
fn earlier_missing_texture_wins_over_a_later_corrupt_embedded_image() {
    let fixture = Fixture::new();
    let mut scene = fixture_scene(&fixture);
    scene["objects"].as_array_mut().unwrap().extend([
        embedded_layer(&fixture, "embedded-valid"),
        embedded_layer(&fixture, "embedded-missing"),
        embedded_layer(&fixture, "embedded-corrupt"),
    ]);
    fixture.write(
        "materials/embedded-valid.tex",
        &embedded_tex(&png(38), false),
    );
    fixture.write(
        "materials/embedded-corrupt.tex",
        &embedded_tex(b"corrupt PNG", false),
    );
    write_texture_prefetch_scene(&fixture, scene);

    let (one, _) = load_prefetch_fixture(&fixture, 1, &PrefetchFixtureHost::default());
    let host = PrefetchFixtureHost {
        wait_for_markers: true,
        ..Default::default()
    };
    let (four, hits) = load_prefetch_fixture(&fixture, POOL_THREADS, &host);
    let error = four.unwrap_err();
    assert!(matches!(&error, ContentError::Invalid {asset, reason}
        if asset == "materials/embedded-missing.tex" && reason.contains("asset not found")));
    assert_eq!(one.unwrap_err().to_string(), error.to_string());
    assert_eq!(hits, 1, "the earlier valid image came from the same pool");
}

#[test]
fn identical_effects_compile_once_per_load_when_prefetch_is_enabled() {
    let fixture = Fixture::new();
    let mut scene = fixture_scene(&fixture);
    let layer = scene["objects"][0].clone();
    scene["objects"].as_array_mut().unwrap().push(layer);
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());

    let enabled = PrefetchFixtureHost::default();
    let disabled = PrefetchFixtureHost::default();
    let bounded = PrefetchFixtureHost::default();
    let (deduped, _) = load_prefetch_fixture(&fixture, POOL_THREADS, &enabled);
    let (original, _) = load_prefetch_fixture(&fixture, 0, &disabled);
    let (uncached, _) = with_scene_shader_prefetch_budget(0, || {
        load_prefetch_fixture(&fixture, POOL_THREADS, &bounded)
    });
    let original = format!("{:?}", original.unwrap());
    assert_eq!(format!("{:?}", deduped.unwrap()), original);
    assert_eq!(format!("{:?}", uncached.unwrap()), original);
    assert_eq!(enabled.compiles.load(Relaxed), 1);
    assert_eq!(disabled.compiles.load(Relaxed), 2);
    assert_eq!(bounded.compiles.load(Relaxed), 2);
}

#[test]
fn shader_memo_budget_retries_the_second_prepare_and_preserves_the_scene() {
    const LATER: &str = "memo-budget-later.json";

    #[derive(Default)]
    struct Calls {
        key_bytes: usize,
        first_response_bytes: usize,
        first_compile_started: bool,
        later_worker_calls: usize,
        later_loader_calls: usize,
    }

    #[derive(Default)]
    struct Host {
        wait_for_worker: bool,
        inner: PrefetchFixtureHost,
        calls: Mutex<Calls>,
        changed: Condvar,
    }

    impl ShaderCompileHost for Host {
        fn transact(
            &self,
            request: &CompileRequest,
            deadline: Instant,
            cancel: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            let worker = shader_host::is_prefetch_thread();
            if self.wait_for_worker {
                let mut calls = self.calls.lock().expect("fixture call counts poisoned");
                match request {
                    CompileRequest::Prepare(source) if source.label == LATER && worker => {
                        let (calls, _) = self
                            .changed
                            .wait_timeout_while(
                                calls,
                                deadline.saturating_duration_since(Instant::now()),
                                |calls| !calls.first_compile_started,
                            )
                            .expect("fixture call counts poisoned while waiting for Compile");
                        assert!(calls.first_compile_started);
                    }
                    CompileRequest::Compile { pipeline, .. }
                        if pipeline.label == "original-effect.json" =>
                    {
                        calls.first_compile_started = true;
                        self.changed.notify_all();
                        let (calls, _) = self
                            .changed
                            .wait_timeout_while(
                                calls,
                                deadline.saturating_duration_since(Instant::now()),
                                |calls| calls.later_worker_calls == 0,
                            )
                            .expect("fixture call counts poisoned while waiting for Prepare");
                        assert_eq!(calls.later_worker_calls, 1);
                    }
                    _ => {}
                }
            }
            let response = self.inner.transact(request, deadline, cancel)?;
            if let CompileRequest::Prepare(source) = request {
                let mut calls = self.calls.lock().expect("fixture call counts poisoned");
                calls.key_bytes += serde_json::to_vec(request).unwrap().len();
                if source.label == LATER {
                    if worker {
                        calls.later_worker_calls += 1;
                        self.changed.notify_all();
                    } else {
                        calls.later_loader_calls += 1;
                    }
                } else {
                    assert_eq!(source.label, "original-effect.json");
                    calls.first_response_bytes = serde_json::to_vec(&response).unwrap().len();
                }
            }
            Ok(response)
        }
    }

    let fixture = Fixture::new();
    fixture.write(
        LATER,
        br#"{"passes":[{"material":"materials/original.json"}]}"#,
    );
    let mut scene = fixture_scene(&fixture);
    scene["objects"][0]["effects"]
        .as_array_mut()
        .unwrap()
        .push(json!({"file": LATER, "passes": [{}]}));
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());

    let baseline = Host::default();
    let (serial, _) = load_prefetch_fixture(&fixture, 0, &baseline);
    let calls = baseline.calls.into_inner().unwrap();
    assert!(calls.first_response_bytes > 0);
    assert_eq!(calls.later_loader_calls, 1);
    let budget = calls.key_bytes + calls.first_response_bytes;

    let bounded = Host {
        wait_for_worker: true,
        ..Host::default()
    };
    let (parallel, _) =
        with_scene_shader_prefetch_budget(budget, || load_prefetch_fixture(&fixture, 1, &bounded));
    assert_eq!(
        format!("{:?}", parallel.unwrap()),
        format!("{:?}", serial.unwrap())
    );
    let calls = bounded.calls.into_inner().unwrap();
    assert_eq!(calls.later_worker_calls, 1);
    assert_eq!(
        calls.later_loader_calls, 1,
        "the second Prepare must be retried in order"
    );
}

#[test]
fn media_stand_in_warning_matches_the_sequential_load() {
    let fixture = Fixture::new();
    let load = |threads, media_name| {
        let material = json!({"passes": [{
            "shader": "genericimage2",
            "textures": ["source"],
            "usertextures": [{"name": media_name, "type": "system"}]
        }]});
        fixture.write(
            "materials/source.json",
            &serde_json::to_vec(&material).unwrap(),
        );
        let ((scene, _), warnings) = wlr_content::collect_warnings(|| {
            load_prefetch_fixture(&fixture, threads, &PrefetchFixtureHost::default())
        });
        assert_eq!(
            warnings.len(),
            1,
            "the ordered load must emit the media warning"
        );
        assert_eq!(warnings[0].asset, media_name);
        (format!("{:?}", scene.unwrap()), warnings[0].message.clone())
    };
    let serial = load(0, "$mediaScenePrefetchWarningSerial");
    let parallel = load(POOL_THREADS, "$mediaScenePrefetchWarningParallel");
    assert_eq!(serial, parallel);
    assert_eq!(
        parallel.1,
        "media integration unavailable; showing the authored texture source in slot 0"
    );
}

#[test]
fn single_pass_prefetch_serves_later_effects_and_preserves_scene_and_warnings() {
    use serde_json::json;

    let fixture = Fixture::new();
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    let effects = data["objects"][0]["effects"].as_array_mut().unwrap();
    for file in [
        "second-effect.json",
        "third-effect.json",
        "fourth-effect.json",
    ] {
        fixture.write(
            file,
            br#"{"passes":[{"material":"materials/original.json"}]}"#,
        );
        effects.push(json!({"file":file,"passes":[{
            "constantshadervalues":{"exact_gain":{"user":"missing-gain","value":0.7}}
        }]}));
    }
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    shader_host::assert_prefetch_parity(
        |shader_host| {
            let options = SceneLoadOptions {
                shader_host,
                deadline: Instant::now() + Duration::from_secs(30),
                cancel: &|| false,
            };
            wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
        },
        Some("fourth-effect.json"),
    );
}

#[test]
fn earlier_prepare_or_texture_error_wins_over_a_later_speculative_failure() {
    use serde_json::json;
    use std::sync::{Condvar, Mutex};
    use wlr_content::shader::{
        model::{CompileRequest, CompileResponse},
        with_scene_shader_prefetch_threads,
        worker::{ShaderCompileHost, ShaderHostError},
    };

    struct OrderedFailures {
        fail_earlier_shader: bool,
        wait_for_later: bool,
        later_failed: Mutex<bool>,
        completed: Condvar,
    }

    impl OrderedFailures {
        fn wait_for_later_failure(&self, deadline: Instant) {
            let (failed, _) = self
                .completed
                .wait_timeout_while(
                    self.later_failed
                        .lock()
                        .expect("fixture failure state poisoned"),
                    deadline.saturating_duration_since(Instant::now()),
                    |failed| !*failed,
                )
                .expect("fixture failure state poisoned while waiting");
            assert!(
                *failed,
                "the later speculative Prepare must already have failed"
            );
        }
    }

    impl ShaderCompileHost for OrderedFailures {
        fn transact(
            &self,
            request: &CompileRequest,
            deadline: Instant,
            cancel: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            match request {
                CompileRequest::Prepare(source) if source.label == "later-effect.json" => {
                    assert!(shader_host::is_prefetch_thread());
                    *self
                        .later_failed
                        .lock()
                        .expect("fixture failure state poisoned") = true;
                    self.completed.notify_all();
                    Err(ShaderHostError::Failed("later Prepare failed".into()))
                }
                CompileRequest::Prepare(source)
                    if self.fail_earlier_shader && source.label == "earlier-effect.json" =>
                {
                    if self.wait_for_later {
                        self.wait_for_later_failure(deadline);
                    }
                    let reason = if shader_host::is_prefetch_thread() {
                        "discard this speculative failure"
                    } else {
                        "earlier Prepare failed on the loader"
                    };
                    Err(ShaderHostError::Failed(reason.into()))
                }
                CompileRequest::Compile { pipeline, .. }
                    if self.wait_for_later && pipeline.label == "original-effect.json" =>
                {
                    self.wait_for_later_failure(deadline);
                    shader_host::InProcess.transact(request, deadline, cancel)
                }
                _ => shader_host::InProcess.transact(request, deadline, cancel),
            }
        }
    }

    let fixture = Fixture::new();
    for file in ["earlier-effect.json", "later-effect.json"] {
        fixture.write(
            file,
            br#"{"passes":[{"material":"materials/original.json"}]}"#,
        );
    }
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    for fail_earlier_shader in [true, false] {
        let earlier = if fail_earlier_shader {
            json!({})
        } else {
            json!({"textures":[null,"missing-mask"]})
        };
        let scene = json!({
            "general":{"orthogonalprojection":{"width":2,"height":2}},
            "objects":[{"image":"models/source.json","size":"2 2","effects":[
                {"file":"original-effect.json","passes":[{}]},
                {"file":"earlier-effect.json","passes":[earlier]},
                {"file":"later-effect.json","passes":[{}]}
            ]}]
        });
        fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap());
        let load_error = |threads| {
            let host = OrderedFailures {
                fail_earlier_shader,
                wait_for_later: threads == 4,
                later_failed: Mutex::new(false),
                completed: Condvar::new(),
            };
            let options = SceneLoadOptions {
                shader_host: &host,
                deadline: Instant::now() + Duration::from_secs(30),
                cancel: &|| false,
            };
            let error = with_scene_shader_prefetch_threads(threads, || {
                wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options)
            })
            .unwrap_err();
            if threads == 4 {
                assert!(
                    *host
                        .later_failed
                        .lock()
                        .expect("fixture failure state poisoned")
                );
            }
            error
        };
        let one = load_error(1);
        let four = load_error(4);
        let ContentError::Invalid { asset, reason } = &four else {
            panic!("expected the first invalid asset, got {four:?}");
        };
        if fail_earlier_shader {
            assert_eq!(asset, "earlier-effect.json");
            assert_eq!(reason, "earlier Prepare failed on the loader");
        } else {
            assert_eq!(asset, "materials/missing-mask.tex");
            assert!(reason.contains("asset not found"));
        }
        assert_eq!(std::mem::discriminant(&one), std::mem::discriminant(&four));
        assert_eq!(one.to_string(), four.to_string());
        assert_eq!(load_error(0).to_string(), four.to_string());
    }
}

#[test]
fn scene_has_ready_owned_authored_pass_only_with_explicit_host_worker() {
    let fixture = Fixture::new();
    assert!(
        matches!(wlr_content::load_scene(&fixture.0,None),Err(ContentError::Unsupported{feature,..})if feature=="image effect")
    );
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let [ImageEffect::AuthoredPass(pass)] = scene.images[0].effects.as_slice() else {
        panic!("real scene hook must retain one ready generic pass")
    };
    assert_eq!(pass.output_extent, [2, 2]);
    assert_eq!(
        pass.pipeline.samplers.len(),
        2,
        "inactive invalid sampler defaults never become Host asset reads"
    );
    assert!(
        pass.pipeline
            .samplers
            .iter()
            .all(|sampler| sampler.slot <= 1)
    );
    let mask = pass.textures[&1]
        .asset_texture()
        .expect("active asset retained by prepared pass");
    assert_eq!(mask.info.storage, [2, 2]);
    assert_eq!(mask.mips.len(), 1);
    assert_eq!(source_copy(&scene).info.storage, [2, 2]);
    assert!(
        pass.uniforms
            .iter()
            .any(|block| !block.time_offsets.is_empty())
    );
    assert_eq!(
        pass.program.route,
        wlr_content::shader::model::CompilerRoute::NagaGlsl
    );
    assert!(
        pass.pipeline
            .uniform_blocks
            .iter()
            .flat_map(|b| &b.fields)
            .any(|f| f.material.as_deref() == Some("exact_gain")
                && f.value == Some(wlr_content::shader::model::ConstantValue::Float(0.7)))
    );
    let cancelled = SceneLoadOptions {
        cancel: &(|| true),
        ..options
    };
    assert!(
        matches!(wlr_content::load_scene_with_options(&fixture.0,None,&metadata,&cancelled),Err(ContentError::Invalid{reason,..})if reason.contains("cancelled"))
    );
}

#[test]
fn property_animation_constant_uses_packed_base_for_authored_base_and_effect() {
    use serde_json::json;
    use wlr_content::ImageSource;

    let fixture = Fixture::new();
    fixture.write(
        "project.json",
        br#"{"type":"scene","file":"scene.json","general":{"properties":{"gain":{"type":"slider","value":0.5}}}}"#,
    );
    let timeline = json!({
        "c0": [{"frame": 0, "value": 0}, {"frame": 30, "value": 0.25}],
        "relative": true,
        "options": {"fps": 30, "length": 30, "mode": "single"}
    });
    let base_material = json!({"passes":[{
        "shader": "animated-base", "textures": ["source"], "constantshadervalues": {
            "tint": {"value": "0.25 0.5 0.75", "animation": timeline},
            "host": {"value": "0 0 0", "animation": timeline}
        }
    }]});
    fixture.write(
        "materials/source.json",
        &serde_json::to_vec(&base_material).unwrap(),
    );
    let vertex = std::fs::read(fixture.0.join("shaders/original-copper.vert")).unwrap();
    fixture.write("shaders/animated-base.vert", &vertex);
    fixture.write(
        "shaders/animated-base.frag",
        br#"uniform sampler2D g_Texture0;
uniform vec3 tint; // {"material":"tint"}
uniform vec3 g_Color; // {"material":"host"}
varying vec2 uv;
void main(){gl_FragColor=texSample2D(g_Texture0,uv)*vec4(tint*g_Color,1.0);}"#,
    );
    let data = json!({
        "general": {"orthogonalprojection": {"width": 2, "height": 2}},
        "objects": [{
            "image": "models/source.json", "size": "2 2",
            "effects": [{"file": "original-effect.json", "passes": [{
                "constantshadervalues": {
                    "exact_gain": {"value": 0.125, "user": "gain", "animation": timeline}
                }
            }]}]
        }]
    });
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());

    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let load = || {
        wlr_content::collect_warnings(|| {
            wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap()
        })
    };
    let (scene, warnings) = load();
    assert_eq!(scene.property_animation_count(), 2);
    assert!(scene.script_constant().is_none());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].message.contains("constantshadervalues.host"));
    let ImageSource::AuthoredBase(base) = &scene.images[0].source else {
        panic!("expected authored base");
    };
    let [ImageEffect::AuthoredPass(effect)] = scene.images[0].effects.as_slice() else {
        panic!("expected authored effect");
    };
    for (pass, key, components, expected) in [
        (base, "tint", 3, [0.5, 0.5, 0.75, 0.0]),
        (effect, "exact_gain", 1, [0.75, 0.0, 0.0, 0.0]),
    ] {
        let fields: Vec<_> = pass
            .uniforms
            .iter()
            .flat_map(|uniform| &uniform.animated)
            .collect();
        let [field] = fields.as_slice() else {
            panic!("expected one animated binding for {key}");
        };
        assert_eq!((field.key.as_str(), field.components), (key, components));
        assert_eq!(field.animation.sample(1.0), expected);
    }

    let mut data = data;
    data["objects"][0]["effects"][0]["passes"][0]["constantshadervalues"]["exact_gain"]["animation"]
        ["c1"] = timeline["c0"].clone();
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let (scene, warnings) = load();
    assert_eq!(scene.property_animation_count(), 1);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.message.contains("exact_gain"))
            .count(),
        1
    );

    data["objects"][0]["effects"][0]["passes"][0]["constantshadervalues"]["exact_gain"]["script"] =
        json!("export function update(value) { return value; }");
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let (scene, warnings) = load();
    assert_eq!(scene.property_animation_count(), 1);
    assert_eq!(scene.script_constant().unwrap().key, "exact_gain");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|warning| { warning.message.contains("exact_gain: script owns property") })
    );
}

#[test]
fn property_animation_fullscreen_effect_accepts_editor_handles() {
    use serde_json::json;
    use wlr_content::{ImageSource, PassTexture};

    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.0.join("models/util")).unwrap();
    fixture.write(
        "models/util/fullscreenlayer.json",
        br#"{"material":"materials/source.json","fullscreen":true,"passthrough":true}"#,
    );
    fixture.write(
        "materials/source.json",
        br#"{"passes":[{"shader":"snapshot","textures":["_rt_FullFrameBuffer"]}]}"#,
    );
    fixture.write(
        "shaders/snapshot.vert",
        b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}",
    );
    fixture.write(
        "shaders/snapshot.frag",
        b"uniform sampler2D g_Texture0;varying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}",
    );
    fixture.write(
        "materials/original.json",
        br#"{"passes":[{"shader":"original-copper"}]}"#,
    );
    fixture.write(
        "shaders/original-copper.frag",
        br#"uniform sampler2D g_Texture0;
uniform float brightness; // {"material":"Brightness","default":0}
varying vec2 uv;
void main(){gl_FragColor=texSample2D(g_Texture0,uv)*vec4(vec3(1.0+brightness),1.0);}"#,
    );
    let data = json!({
        "general": {"orthogonalprojection": {"width": 2, "height": 2}},
        "objects": [{
            "image": "models/util/fullscreenlayer.json", "parallaxDepth": "0 0",
            "effects": [{
                "file": "original-effect.json",
                "visible": {"user": "intro", "value": true},
                "passes": [{"constantshadervalues": {
                    "Brightness": {"value": 0, "animation": {
                        "c0": [
                            {"frame": 0, "value": -1, "front": {"enabled": true, "magic": true, "x": 1, "y": 0}},
                            {"frame": 120, "value": 1, "back": {"enabled": true, "magic": true, "x": -1, "y": 0}}
                        ],
                        "options": {"fps": 30, "length": 120, "mode": "single", "wraploop": null}
                    }}
                }}]
            }]
        }]
    });
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let (scene, warnings) = wlr_content::collect_warnings(|| {
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap()
    });
    let image = &scene.images[0];
    let ImageSource::AuthoredBase(base) = &image.source else {
        panic!("expected authored snapshot base");
    };
    assert!(matches!(&base.textures[&0], PassTexture::SceneSnapshot(read) if !read.layer_quad));
    let [ImageEffect::AuthoredPass(effect)] = image.effects.as_slice() else {
        panic!("expected enabled authored effect");
    };
    assert_eq!(scene.property_animation_count(), 1, "{warnings:?}");
    let field = effect
        .uniforms
        .iter()
        .flat_map(|block| &block.animated)
        .find(|field| field.key == "Brightness")
        .expect("brightness reaches the prepared uniform");
    assert_eq!(field.animation.sample(0.0)[0], -1.0);
    assert_eq!(field.animation.sample(10.0)[0], 1.0);
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.message.contains("Brightness"))
    );
}

#[test]
fn modified_godrays_uses_one_authored_graph_plan_without_weakening_legacy_guards() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.0.join("effects/godrays")).unwrap();
    std::fs::create_dir_all(fixture.0.join("shaders/effects")).unwrap();
    fixture.write(
        "shaders/effects/godrays_cast.vert",
        b"// deliberately first-party, not the native identity\nvoid main(){}",
    );
    fixture.write("effects/godrays/effect.json", br#"{"fbos":[{"name":"halfA","scale":2,"format":"rgba8888"},{"name":"halfB","scale":2,"format":"rgba8888"}],"passes":[{"material":"materials/original.json","target":"halfA","bind":[{"name":"previous","index":0}]},{"material":"materials/original.json","target":"halfB","bind":[{"name":"halfA","index":0}]},{"material":"materials/original.json","target":"halfA","bind":[{"name":"halfB","index":0}]},{"material":"materials/original.json","target":"halfB","bind":[{"name":"halfA","index":0}]},{"material":"materials/original.json","bind":[{"name":"halfB","index":0},{"name":"previous","index":1}]}]}"#);
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    data["objects"][0]["effects"] = serde_json::json!([{"file":"effects/godrays/effect.json","passes":[{"constantshadervalues":{"exact_gain":0.7}},{},{},{},{"textures":[null,"_rt_imageLayerComposite_12_a"]}]}]);
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let legacy = wlr_content::load_scene(&fixture.0, None).unwrap_err();
    assert!(matches!(legacy, ContentError::Unsupported { .. }));
    assert!(legacy.to_string().contains("modified shader"));
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let passes: Vec<_> = scene.images[0]
        .effects
        .iter()
        .map(|effect| match effect {
            ImageEffect::AuthoredPass(pass) => pass,
            other => panic!("modified source must use authored execution: {other:?}"),
        })
        .collect();
    assert_eq!(passes.len(), 5);
    for (draw, pass) in passes.iter().enumerate() {
        assert_eq!(pass.output_extent, if draw < 4 { [1, 1] } else { [2, 2] });
        assert!(
            matches!(pass.context, wlr_content::PassContext::LocalEffect(local) if local.draw == draw as u32)
        );
    }
    assert!(
        passes[0]
            .pipeline
            .uniform_blocks
            .iter()
            .flat_map(|block| &block.fields)
            .any(|field| field.material.as_deref() == Some("exact_gain")
                && field.value == Some(wlr_content::shader::model::ConstantValue::Float(0.7)))
    );
    assert!(
        matches!(passes[4].textures.get(&1), Some(wlr_content::PassTexture::LocalTarget { id, .. }) if id.version == 0),
        "definition previous remains authoritative over an instance alias"
    );
    let original_wgsl = &passes[0].program.fragment.wgsl;
    let fragment = std::fs::read_to_string(fixture.0.join("shaders/original-copper.frag")).unwrap();
    fixture.write(
        "shaders/original-copper.frag",
        fragment.replace("*gain*", "*(gain+0.125)*").as_bytes(),
    );
    let changed =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let ImageEffect::AuthoredPass(changed) = &changed.images[0].effects[0] else {
        panic!("authored mutation")
    };
    assert_ne!(
        original_wgsl, &changed.program.fragment.wgsl,
        "actual supplied math must survive routing"
    );
    fixture.write("shaders/original-copper.frag", b"uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;\nuniform float gain; // {\"material\":\"exact_gain\",\"default\":0.2}\nvarying vec2 uv;\n#if NOISE\nvarying vec2 absentNoise;\n#endif\nvoid main(){gl_FragColor=texSample2D(g_Texture0,uv)*gain*texSample2D(g_Texture1,uv).r;\n#if NOISE\ngl_FragColor+=vec4(absentNoise,0.0,0.0);\n#endif\n}");
    data["objects"][0]["effects"][0]["passes"][0]["combos"] = serde_json::json!({"NOISE":1});
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let missing =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap_err();
    assert!(
        missing.to_string().contains("linked_varyings"),
        "missing NOISE varying must not be suppressed: {missing}"
    );
    fixture.write("shaders/original-copper.frag", fragment.as_bytes());
    data["objects"][0]["effects"][0]["passes"][0]["combos"] = serde_json::json!({});
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    fixture.write(
        "shaders/effects/godrays_cast.vert",
        &vec![b' '; (1 << 20) + 1],
    );
    assert!(
        matches!(wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options),
            Err(wlr_content::ContentError::Invalid { asset, reason })
            if asset == "shaders/effects/godrays_cast.vert" && reason == "not a regular file or exceeds byte limit"),
        "valid graph must fail specifically at the source byte limit"
    );
    let cancelled = SceneLoadOptions {
        cancel: &(|| true),
        ..options
    };
    assert!(wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &cancelled).is_err());
}

/// 2210521967/2292746477 shape: a pack's modified `tint.frag` compiles on the
/// authored route (decision `scene/modified-tint-authored-path`); without a shader host it stays refused.
#[test]
fn modified_tint_selects_authored_pass_and_keeps_legacy_refusal() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.0.join("effects/tint")).unwrap();
    std::fs::create_dir_all(fixture.0.join("shaders/effects")).unwrap();
    fixture.write(
        "effects/tint/effect.json",
        br#"{"passes":[{"material":"materials/tint.json"}]}"#,
    );
    fixture.write("materials/tint.json",br#"{"passes":[{"shader":"effects/tint","blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull"}]}"#);
    fixture.write("shaders/effects/tint.vert",b"uniform mat4 g_ModelViewProjectionMatrix;attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}");
    fixture.write("shaders/effects/tint.frag", b"// first-party modified tint\nvarying vec2 uv;uniform sampler2D g_Texture0;\nuniform vec3 u_Color; // {\"material\":\"color\",\"default\":\"1 0 0\"}\nvoid main(){vec4 c=texSample2D(g_Texture0,uv);gl_FragColor=vec4(c.rgb*u_Color,c.a);}");
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    data["objects"][0]["effects"] = serde_json::json!([{"file":"effects/tint/effect.json","passes":[{"constantshadervalues":{"color":"0 1 0"}}]}]);
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let legacy = wlr_content::load_scene(&fixture.0, None).unwrap_err();
    assert!(legacy.to_string().contains("modified shader"), "{legacy}");
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let [ImageEffect::AuthoredPass(pass)] = scene.images[0].effects.as_slice() else {
        panic!("one authored tint pass, not native Tint")
    };
    assert!(
        pass.pipeline
            .uniform_blocks
            .iter()
            .flat_map(|b| &b.fields)
            .any(|f| f.material.as_deref() == Some("color"))
    );
}

#[test]
fn modified_ripple_selects_authored_three_texture_pass_and_keeps_legacy_refusal() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.0.join("effects/waterripple")).unwrap();
    std::fs::create_dir_all(fixture.0.join("shaders/effects")).unwrap();
    fixture.write(
        "effects/waterripple/effect.json",
        br#"{"passes":[{"material":"materials/ripple.json"}]}"#,
    );
    fixture.write("materials/ripple.json",br#"{"passes":[{"shader":"firstparty-ripple","blending":"normal","depthtest":"disabled","depthwrite":"disabled","cullmode":"nocull","textures":[null,"original-mask","original-mask"]}]}"#);
    fixture.write(
        "shaders/effects/waterripple.vert",
        b"// first-party source differs from native identity\nvoid main(){}",
    );
    fixture.write("shaders/firstparty-ripple.vert",b"attribute vec3 a_Position;attribute vec2 a_TexCoord;varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}");
    // An unused absent input is legal; making it read below must remain strict.
    let fragment = "varying vec2 uv;varying vec2 unusedScroll;uniform sampler2D g_Texture0;uniform sampler2D g_Texture1;uniform sampler2D g_Texture2;\nuniform float strength; // {\"material\":\"ripplestrength\",\"default\":0.1}\nvoid main(){vec2 displacement=texSample2D(g_Texture2,uv).xy*strength*strength*texSample2D(g_Texture1,uv).r;gl_FragColor=texSample2D(g_Texture0,uv+displacement);}";
    fixture.write("shaders/firstparty-ripple.frag", fragment.as_bytes());
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.0.join("scene.json")).unwrap()).unwrap();
    data["objects"][0]["effects"] = serde_json::json!([{"file":"effects/waterripple/effect.json","passes":[{"constantshadervalues":{"ripplestrength":0.12}}]}]);
    fixture.write("scene.json", &serde_json::to_vec(&data).unwrap());
    let legacy = wlr_content::load_scene(&fixture.0, None).unwrap_err();
    assert!(matches!(legacy, ContentError::Unsupported { .. }));
    assert!(legacy.to_string().contains("modified shader"));
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let scene =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let [ImageEffect::AuthoredPass(pass)] = scene.images[0].effects.as_slice() else {
        panic!("one supplied draw")
    };
    assert_eq!(pass.output_extent, [2, 2]);
    assert_eq!(pass.textures.len(), 3);
    assert_eq!(source_copy(&scene).info.logical, [2, 2]);
    assert!(matches!(
        pass.textures.get(&0),
        Some(wlr_content::PassTexture::CurrentImage(_))
    ));
    for slot in [1, 2] {
        assert!(matches!(
            pass.textures.get(&slot),
            Some(wlr_content::PassTexture::Asset(_) | wlr_content::PassTexture::SharedAsset(_))
        ));
    }
    assert!(
        pass.pipeline
            .uniform_blocks
            .iter()
            .flat_map(|b| &b.fields)
            .any(|f| f.material.as_deref() == Some("ripplestrength")
                && f.value == Some(wlr_content::shader::model::ConstantValue::Float(0.12)))
    );
    fixture.write(
        "shaders/firstparty-ripple.frag",
        fragment
            .replace("uv+displacement", "uv+displacement+unusedScroll")
            .as_bytes(),
    );
    let error =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap_err();
    assert!(
        error.to_string().contains("linked_varyings"),
        "read absent input stays strict: {error}"
    );
}

#[path = "support/local_multipass.rs"]
pub mod prefix_controls;

#[test]
fn canonical_scene_snapshots_preserve_order_and_refuse_forged_capabilities() {
    use wlr_content::{ImageSource, PassTexture, SceneDraw, SceneSnapshotRead, TextureAddress};
    let worker = &shader_host::InProcess;
    let deadline = Instant::now() + Duration::from_secs(30);
    let (fixture, mut scene) = prefix_controls::snapshot_fixture(worker, deadline).unwrap();
    assert_eq!(
        scene.validated_draw_order().unwrap(),
        vec![
            SceneDraw::Image(0),
            SceneDraw::Image(1),
            SceneDraw::Image(2),
            SceneDraw::Image(3)
        ]
    );
    for index in [1, 3] {
        let image = &scene.images[index];
        assert_eq!(image.size, [4.0, 2.0]);
        assert_eq!(image.origin, [2.0, 1.0, 0.0]);
        let ImageSource::AuthoredBase(pass) = &image.source else {
            panic!("executed visible snapshot base")
        };
        let PassTexture::SceneSnapshot(read) = &pass.textures[&0] else {
            panic!("host prefix authority")
        };
        assert_eq!(read.before_draw, index);
        assert_eq!(read.extent, [4, 2]);
        assert_eq!(read.sampling, SceneSnapshotRead::sampling_policy());
    }
    // The second no-effect consumer remains an executable pass, never skipped.
    assert!(scene.images[3].effects.is_empty());
    let order = scene.draw_order.take().unwrap();
    assert!(
        scene.validated_draw_order().is_err(),
        "legacy implicit order cannot grant snapshot reads"
    );
    scene.draw_order = Some(order);
    scene.clear_color[3] = 0.5;
    assert!(scene.validated_draw_order().is_err());
    scene.clear_color[3] = 1.0;
    scene.draw_order.as_mut().unwrap().swap(0, 1);
    assert!(scene.validated_draw_order().is_err());
    scene.draw_order.as_mut().unwrap().swap(0, 1);
    scene
        .draw_order
        .as_mut()
        .unwrap()
        .push(SceneDraw::Particles {
            start: usize::MAX,
            len: 2,
        });
    assert!(scene.validated_draw_order().is_err());
    scene.draw_order.as_mut().unwrap().pop();
    let ImageSource::AuthoredBase(pass) = &mut scene.images[1].source else {
        unreachable!()
    };
    let PassTexture::SceneSnapshot(read) = pass.textures.get_mut(&0).unwrap() else {
        unreachable!()
    };
    read.sampling.address = TextureAddress::Repeat;
    assert!(scene.validated_draw_order().is_err());
    let metadata = wlr_content::load_project(fixture.root()).unwrap();
    let prefix_material = std::fs::read(fixture.root().join("materials/prefix.json")).unwrap();
    for alias in ["_alias_external", "_rt_future"] {
        fixture
            .write(
                "materials/prefix.json",
                format!("{{\"passes\":[{{\"shader\":\"prefix\",\"textures\":[\"{alias}\"]}}]}}")
                    .as_bytes(),
            )
            .unwrap();
        let error = fixture.load(worker, deadline).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("active framebuffer or alias texture"),
            "{error}"
        );
    }
    fixture
        .write("materials/prefix.json", &prefix_material)
        .unwrap();
    fixture
        .write(
            "shaders/genericparticle.vert",
            include_bytes!("../src/shader/reference/genericparticle.vert"),
        )
        .unwrap();
    fixture
        .write(
            "shaders/genericparticle.frag",
            include_bytes!("../src/shader/reference/genericparticle.frag"),
        )
        .unwrap();
    fixture.write("materials/snapshot-particle.json",br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["source1"]}]}"#).unwrap();
    let mut node = serde_json::json!({"flags":0,"maxcount":1,"material":"materials/snapshot-particle.json","emitter":[{"name":"sphererandom","rate":1}],"initializer":[{"name":"lifetimerandom","min":10,"max":10}],"operator":[],"starttime":1});
    fixture
        .write(
            "particles/snapshot-leaf.json",
            &serde_json::to_vec(&node).unwrap(),
        )
        .unwrap();
    node["children"] = serde_json::json!([{"name":"particles/snapshot-leaf.json"}]);
    fixture
        .write(
            "particles/snapshot-root.json",
            &serde_json::to_vec(&node).unwrap(),
        )
        .unwrap();
    let mut data: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("scene.json")).unwrap()).unwrap();
    data["objects"].as_array_mut().unwrap().insert(
        2,
        serde_json::json!({"particle":"particles/snapshot-root.json","origin":"2 1 0"}),
    );
    fixture
        .write("scene.json", &serde_json::to_vec(&data).unwrap())
        .unwrap();
    let interleaved = fixture.load(worker, deadline).unwrap();
    assert_eq!(interleaved.particles.len(), 2);
    assert_eq!(
        interleaved.validated_draw_order().unwrap(),
        vec![
            SceneDraw::Image(0),
            SceneDraw::Image(1),
            SceneDraw::Particles { start: 0, len: 2 },
            SceneDraw::Image(2),
            SceneDraw::Image(3)
        ],
        "particle children remain contiguous at authored source position"
    );
    let options = SceneLoadOptions {
        shader_host: worker,
        deadline,
        cancel: &(|| true),
    };
    let cancelled = wlr_content::load_scene_with_options(fixture.root(), None, &metadata, &options)
        .unwrap_err();
    assert!(
        matches!(&cancelled, ContentError::Invalid { asset, reason } if asset == "scene.json" && reason == "scene preparation cancelled"),
        "{cancelled}"
    );
}

#[test]
fn local_history_copy_is_typed_ordered_and_material_overrides_skip_commands() {
    use wlr_content::shader::model::ConstantValue;
    use wlr_content::{LocalTargetId, PassContext, PassTexture};
    let worker = &shader_host::InProcess;
    let deadline = Instant::now() + Duration::from_secs(45);
    let (fixture, scene) = prefix_controls::history_fixture(worker, deadline, None).unwrap();
    assert_eq!(scene.images.len(), 2);
    for (index, image) in scene.images.iter().enumerate() {
        assert_eq!(image.effects.len(), 3);
        let ImageEffect::AuthoredPass(first) = &image.effects[0] else {
            panic!("first draw")
        };
        let ImageEffect::LocalCopy(copy) = &image.effects[1] else {
            panic!("typed copy")
        };
        let ImageEffect::AuthoredPass(last) = &image.effects[2] else {
            panic!("second material override")
        };
        assert!(matches!(first.context,PassContext::LocalEffect(local) if local.draw==0));
        assert!(matches!(last.context,PassContext::LocalEffect(local) if local.draw==2));
        assert_eq!(copy.local.draw, 1);
        assert_eq!(
            copy.source,
            LocalTargetId {
                scope: copy.local.scope,
                version: 1
            }
        );
        assert_eq!(copy.destination.scope, copy.local.scope);
        assert_eq!(copy.extent, [2, 2]);
        assert!(
            matches!(first.textures[&1],PassTexture::LocalHistory{id,..} if id==copy.destination)
        );
        assert!(matches!(last.textures[&0],PassTexture::LocalTarget{id,..} if id==copy.source));
        assert!(!first.pipeline.combos.contains_key("MASK"));
        assert!(
            !first.pipeline.discovered_combos.contains_key("MASK"),
            "metadata default does not bind a missing instance slot"
        );
        assert!(
            !first.textures.contains_key(&2),
            "MASK off retains strict inactive sampler pruning"
        );
        for (pass, key, value) in [
            (first.as_ref(), "rate", if index == 0 { 0.5 } else { 0.25 }),
            (last.as_ref(), "gain", 1.0),
        ] {
            assert!(
                pass.pipeline
                    .uniform_blocks
                    .iter()
                    .flat_map(|block| &block.fields)
                    .any(|field| field.material.as_deref() == Some(key)
                        && field.value == Some(ConstantValue::Float(value)))
            );
        }
    }
    let definition: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.root().join("history.json")).unwrap())
            .unwrap();
    for (kind, expected) in [
        ("command", "history_copy_command"),
        ("future", "history_copy_shape"),
        ("self", "history_copy_shape"),
        ("unique", "history_copy_target"),
        ("scale", "history_copy_target"),
    ] {
        let mut changed = definition.clone();
        match kind {
            "command" => changed["passes"][1]["command"] = serde_json::json!("clear"),
            "future" => changed["passes"][1]["source"] = serde_json::json!("not-produced"),
            "self" => changed["passes"][1]["target"] = serde_json::json!("scratch-exact"),
            "unique" => changed["fbos"][0]["unique"] = serde_json::json!(false),
            "scale" => changed["fbos"][0]["scale"] = serde_json::json!(2),
            _ => unreachable!(),
        }
        fixture
            .write("history.json", &serde_json::to_vec(&changed).unwrap())
            .unwrap();
        assert!(
            fixture
                .load(worker, deadline)
                .unwrap_err()
                .to_string()
                .contains(expected),
            "{kind}"
        );
    }
    let mut forward = definition.clone();
    forward["passes"][0]["bind"][1]["name"] = serde_json::json!("never-produced");
    fixture
        .write("history.json", &serde_json::to_vec(&forward).unwrap())
        .unwrap();
    assert!(
        fixture
            .load(worker, deadline)
            .unwrap_err()
            .to_string()
            .contains("local target not yet written")
    );
    let mut huge = definition.clone();
    for target in huge["fbos"].as_array_mut().unwrap() {
        target["scale"] = serde_json::json!(0.00001);
    }
    fixture
        .write("history.json", &serde_json::to_vec(&huge).unwrap())
        .unwrap();
    assert!(
        fixture
            .load(worker, deadline)
            .unwrap_err()
            .to_string()
            .contains("8192")
    );
    fixture
        .write("history.json", &serde_json::to_vec(&definition).unwrap())
        .unwrap();
    for mask in [0, 255] {
        let (_fixture, masked) =
            prefix_controls::history_fixture(worker, deadline, Some(mask)).unwrap();
        let ImageEffect::AuthoredPass(pass) = &masked.images[0].effects[0] else {
            unreachable!()
        };
        assert!(pass.textures[&2].asset_texture().is_some());
        assert!(
            !pass.pipeline.combos.contains_key("MASK"),
            "no explicit specialization in fixture"
        );
        assert_eq!(pass.pipeline.discovered_combos.get("MASK"), Some(&1));
    }
}

#[test]
fn repeated_authored_auxiliary_bindings_retain_one_immutable_full_mip_owner() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<wlr_content::PreparedMaterialTexture>();
    let fixture = Fixture::new();
    let mut tex = std::fs::read(fixture.0.join("materials/original-mask.tex")).unwrap();
    tex[59..63].copy_from_slice(&2u32.to_le_bytes());
    for n in [1u32, 1, 4] {
        tex.extend_from_slice(&n.to_le_bytes());
    }
    tex.extend_from_slice(&[13, 29, 47, 61]);
    fixture.write("materials/original-mask.tex", &tex);
    fixture.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source.json","size":"2 2","effects":[{"file":"original-effect.json","passes":[{}]},{"file":"original-effect.json","passes":[{}]}]}]}"#);
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let options = SceneLoadOptions {
        shader_host: &shader_host::InProcess,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &(|| false),
    };
    let mut scene =
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options).unwrap();
    let [
        ImageEffect::AuthoredPass(first),
        ImageEffect::AuthoredPass(second),
    ] = scene.images[0].effects.as_slice()
    else {
        panic!("two actual compiled authored bindings")
    };
    let a = first.textures[&1].asset_texture().unwrap();
    let b = second.textures[&1].asset_texture().unwrap();
    assert!(std::ptr::eq(a, b));
    assert_eq!(a.mips.len(), 2);
    assert_eq!(a.mips.iter().map(|m| m.bytes.len()).sum::<usize>(), 20);
    assert_eq!(a.mips[1].bytes, [13, 29, 47, 61]);
    scene.images[0].effects.remove(0);
    let ImageEffect::AuthoredPass(remaining) = &scene.images[0].effects[0] else {
        panic!("retained pass")
    };
    assert_eq!(
        remaining.textures[&1].asset_texture().unwrap().mips[1].bytes,
        [13, 29, 47, 61]
    );
}
