//! The disk layer between the load's memo and the worker. CPU-only: the worker
//! is the pure compiler step in this process, behind the same JSON as the IPC.
use super::*;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use wlr_content::{
    ContentWarning, SceneLoadOptions, collect_warnings,
    shader::{
        model::{Comparison, SourceProgram},
        worker::serve,
    },
};
use wlr_host_env::scene_cache::CacheKind;

const IMAGE_VERT: &[u8] =
    include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert");
const IMAGE_FRAG: &[u8] =
    include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag");

/// The worker's pure step; counts the requests it answers, by phase.
#[derive(Default)]
struct Worker {
    calls: AtomicUsize,
    phases: Mutex<BTreeSet<&'static str>>,
}

impl Worker {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ShaderCompileHost for Worker {
    fn transact(
        &self,
        request: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.phases.lock().unwrap().insert(match request {
            CompileRequest::Prepare(_) => "prepare",
            CompileRequest::Compile { .. } => "compile",
            CompileRequest::Compare(_) => "compare",
        });
        let bytes = serde_json::to_vec(request).unwrap();
        let mut response = serve(serde_json::from_slice(&bytes).unwrap());
        if let CompileResponse::Compiled(Ok(program)) = &mut response {
            // Wall-clock compiler timing is telemetry in the otherwise stable Scene Debug.
            program.elapsed_micros = 0;
        }
        let answer = serde_json::to_vec(&response).unwrap();
        Ok(decode_response(request, &answer).unwrap())
    }
}

/// A worker that answers nothing.
struct Failing;

impl ShaderCompileHost for Failing {
    fn transact(
        &self,
        _: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        Err(ShaderHostError::Failed(
            "worker: program_timeout: host/program deadline".into(),
        ))
    }
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<String>>>);

impl Lines {
    fn journal(&self) -> Journal {
        let lines = Arc::clone(&self.0);
        Arc::new(move |line| lines.lock().unwrap().push(line.to_owned()))
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

/// An installed worker binary in a directory of its own.
struct Binary {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Binary {
    fn new(bytes: &[u8]) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wlr-shader-worker");
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self { _dir: dir, path }
    }

    /// Pinned as a scene preparation pins it.
    fn pinned(&self) -> Executable {
        Executable::open(&self.path).unwrap()
    }

    /// As the manager states it when it admits the installation.
    fn identity(&self) -> WorkerIdentity {
        WorkerIdentity::of(&self.pinned()).unwrap()
    }
}

/// A project with a rewritten `genericimage2` (Compare) under an authored
/// effect (Prepare, Compile). `refused` adds a shader its Prepare refuses.
fn project(refused: bool) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };
    write(
        "project.json",
        br#"{"type":"scene","title":"Cached answers","file":"scene.json"}"#,
    );
    write(
        "scene.json",
        br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source.json","size":"2 2","effects":[{"file":"effect.json","passes":[{"constantshadervalues":{"gain":0.7}}]}]}]}"#,
    );
    write(
        "models/source.json",
        br#"{"material":"materials/source.json"}"#,
    );
    write(
        "materials/source.json",
        br#"{"passes":[{"shader":"genericimage2","textures":["source"]}]}"#,
    );
    write("shaders/genericimage2.vert", IMAGE_VERT);
    write(
        "shaders/genericimage2.frag",
        &[IMAGE_FRAG, b"\n// rewritten by the project\n"].concat(),
    );
    write(
        "effect.json",
        br#"{"passes":[{"material":"materials/effect.json"}]}"#,
    );
    write(
        "materials/effect.json",
        br#"{"passes":[{"shader":"tint","textures":[null]}]}"#,
    );
    write(
        "shaders/tint.vert",
        b"attribute vec3 a_Position; attribute vec2 a_TexCoord; uniform mat4 g_ModelViewProjectionMatrix; varying vec2 uv; void main(){gl_Position=mul(vec4(a_Position,1.0),g_ModelViewProjectionMatrix);uv=a_TexCoord;}",
    );
    let fragment: &[u8] = if refused {
        b"#require Unknown\nuniform sampler2D g_Texture0;\nvarying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);}"
    } else {
        b"uniform sampler2D g_Texture0;\nuniform float gain; // {\"material\":\"gain\",\"default\":0.2}\nvarying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv)*gain;}"
    };
    write("shaders/tint.frag", fragment);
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
    write("materials/source.tex", &texture);
    root
}

/// The scene (or refusal) as a snapshot, and the warnings of the load.
fn load(root: &Path, host: &(dyn ShaderCompileHost + Sync)) -> (String, Vec<ContentWarning>) {
    let metadata = wlr_content::load_project(root).unwrap();
    let options = SceneLoadOptions {
        shader_host: host,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    let (scene, warnings) =
        collect_warnings(|| wlr_content::load_scene_with_options(root, None, &metadata, &options));
    (format!("{scene:?}"), warnings)
}

/// Loads `root` through the cache with a fresh worker; every answer is on
/// disk when this returns.
fn load_cached(
    root: &Path,
    cache: &Arc<DiskCache>,
    binary: &Binary,
    lines: &Lines,
) -> ((String, Vec<ContentWarning>), Worker) {
    let worker = Worker::default();
    let disk = Disk::open(Arc::clone(cache), binary.identity(), lines.journal()).unwrap();
    let loaded = load(root, &host(&worker, &binary.pinned(), Some(&disk)));
    drop(disk); // Joins the writer.
    (loaded, worker)
}

fn entries(base: &Path) -> Vec<PathBuf> {
    let dir = base.join("wallarium/scene-cache/shader-results");
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "e"))
        .collect();
    entries.sort();
    entries
}

#[test]
fn second_load_takes_every_answer_from_disk_and_equals_the_first() {
    for refused in [false, true] {
        let root = project(refused);
        let base = tempfile::tempdir().unwrap();
        let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
        let lines = Lines::default();
        let binary = Binary::new(b"\x7fELF worker");

        let uncached = load(root.path(), &Worker::default());
        let (first, worker) = load_cached(root.path(), &cache, &binary, &lines);
        assert_eq!(first, uncached, "the cache does not change the load");
        let phases = worker.phases.into_inner().unwrap();
        if refused {
            assert!(first.0.contains("require_capability"), "{}", first.0);
            assert!(phases.contains("prepare"), "{phases:?}");
        } else {
            assert!(first.0.starts_with("Ok("), "{}", first.0);
            assert_eq!(phases, BTreeSet::from(["compare", "compile", "prepare"]));
        }
        assert!(!entries(base.path()).is_empty());

        let (second, worker) = load_cached(root.path(), &cache, &binary, &lines);
        assert_eq!(worker.calls(), 0, "refused: {refused}");
        assert_eq!(second, first, "refused: {refused}");
        assert_eq!(lines.take(), Vec::<String>::new());
    }
}

#[test]
fn damaged_entries_are_journaled_answered_by_the_worker_and_rewritten() {
    let root = project(false);
    let base = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
    let lines = Lines::default();
    let binary = Binary::new(b"\x7fELF worker");
    let (first, _) = load_cached(root.path(), &cache, &binary, &lines);
    let stored = entries(base.path());
    for path in &stored {
        let mut bytes = std::fs::read(path).unwrap();
        *bytes.last_mut().unwrap() ^= 1; // The body: the header is intact.
        std::fs::write(path, bytes).unwrap();
    }

    let (damaged, worker) = load_cached(root.path(), &cache, &binary, &lines);
    assert_eq!(damaged, first);
    assert!(worker.calls() >= stored.len());
    let journaled = lines.take();
    assert_eq!(journaled.len(), stored.len(), "{journaled:?}");
    assert!(
        journaled
            .iter()
            .all(|line| line == "scene cache: shader-results entry rejected: body hash mismatch"),
        "{journaled:?}"
    );

    let (rewritten, worker) = load_cached(root.path(), &cache, &binary, &lines);
    assert_eq!(rewritten, first);
    assert_eq!(worker.calls(), 0);
    assert_eq!(lines.take(), Vec::<String>::new());
}

fn program(label: &str) -> SourceProgram {
    SourceProgram {
        label: label.into(),
        vertex: String::from_utf8(IMAGE_VERT.to_vec()).unwrap(),
        fragment: String::from_utf8(IMAGE_FRAG.to_vec()).unwrap(),
        material_constants: Default::default(),
        override_constants: Default::default(),
        material_combos: Default::default(),
        override_combos: Default::default(),
        material_textures: Default::default(),
        override_textures: Default::default(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}

fn transact(
    host: &dyn ShaderCompileHost,
    request: &CompileRequest,
) -> Result<CompileResponse, ShaderHostError> {
    host.transact(request, Instant::now() + Duration::from_secs(10), &|| false)
}

#[test]
fn an_answer_of_another_phase_is_rejected_and_replaced() {
    let base = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
    let lines = Lines::default();
    let binary = Binary::new(b"\x7fELF worker");
    let request = CompileRequest::Prepare(program("shaders/genericimage2"));
    let key = cache.key(
        &binary.identity().engine(),
        &serde_json::to_vec(&request).unwrap(),
    );
    let compared = serve(CompileRequest::Compare(Box::new(Comparison {
        supplied: program("shaders/genericimage2"),
        reference: program("shaders/genericimage2"),
    })));
    cache
        .put(&key, &serde_json::to_vec(&compared).unwrap())
        .unwrap();

    let worker = Worker::default();
    let disk = Disk::open(Arc::clone(&cache), binary.identity(), lines.journal()).unwrap();
    let answer = transact(&host(&worker, &binary.pinned(), Some(&disk)), &request);
    drop(disk);
    assert!(matches!(answer, Ok(CompileResponse::Prepared(Ok(_)))));
    assert_eq!(worker.calls(), 1);
    assert_eq!(
        lines.take(),
        [
            "scene cache: shader-results entry rejected: shader response phase mismatch: expected prepare"
        ]
    );
    let Lookup::Hit(body) = cache.get(&key).unwrap() else {
        panic!("the worker's answer replaces the rejected one")
    };
    assert!(matches!(
        decode_response(&request, &body),
        Ok(CompileResponse::Prepared(Ok(_)))
    ));
}

#[test]
fn another_engine_misses_and_failures_are_not_stored() {
    let base = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
    let lines = Lines::default();
    let first = Binary::new(b"\x7fELF worker one");
    let second = Binary::new(b"\x7fELF worker two");
    assert_ne!(first.identity().engine(), second.identity().engine());
    let request = CompileRequest::Prepare(program("shaders/genericimage2"));

    let disk = Disk::open(Arc::clone(&cache), first.identity(), lines.journal()).unwrap();
    let failed = transact(&host(&Failing, &first.pinned(), Some(&disk)), &request);
    assert!(matches!(failed, Err(ShaderHostError::Failed(_))));
    let worker = Worker::default();
    transact(&host(&worker, &first.pinned(), Some(&disk)), &request).unwrap();
    assert_eq!(worker.calls(), 1, "a failure left nothing to read");
    drop(disk);

    let worker = Worker::default();
    let disk = Disk::open(Arc::clone(&cache), second.identity(), lines.journal()).unwrap();
    transact(&host(&worker, &second.pinned(), Some(&disk)), &request).unwrap();
    drop(disk);
    let disk = Disk::open(Arc::clone(&cache), first.identity(), lines.journal()).unwrap();
    transact(&host(&worker, &first.pinned(), Some(&disk)), &request).unwrap();
    drop(disk);
    assert_eq!(
        worker.calls(),
        1,
        "only the other engine reached the worker"
    );
    assert_eq!(lines.take(), Vec::<String>::new());
}

#[test]
fn the_identity_is_the_hash_of_the_pinned_binary_and_survives_the_bootstrap() {
    // Larger than one read, so the positioned reads are chained.
    let bytes: Vec<u8> = b"\x7fELF"
        .iter()
        .copied()
        .chain((0..HASH_CHUNK + 7).map(|index| index as u8))
        .collect();
    let identity = Binary::new(&bytes).identity();
    assert_eq!(
        identity.engine(),
        [ENGINE_TAG, Sha256::digest(&bytes).as_slice()].concat()
    );
    let text = identity.to_string();
    assert_eq!(text.parse::<WorkerIdentity>(), Ok(identity));
    for malformed in ["", "00:1:2:3:4.5:6.7", &text.replace(':', ";"), &text[1..]] {
        assert!(malformed.parse::<WorkerIdentity>().is_err(), "{malformed}");
    }
}

#[test]
fn a_worker_other_than_the_admitted_one_turns_the_cache_off() {
    let base = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
    let lines = Lines::default();
    let binary = Binary::new(b"\x7fELF first build");
    let disk = Disk::open(Arc::clone(&cache), binary.identity(), lines.journal()).unwrap();
    let request = CompileRequest::Prepare(program("shaders/genericimage2"));
    let worker = Worker::default();
    transact(&host(&worker, &binary.pinned(), Some(&disk)), &request).unwrap();

    // Rewritten in place after the manager hashed it: the same inode, another
    // size, mtime and ctime. Its answers must not be served as the old ones.
    std::fs::write(&binary.path, b"\x7fELF second, longer build").unwrap();
    transact(&host(&worker, &binary.pinned(), Some(&disk)), &request).unwrap();
    drop(disk);
    assert_eq!(worker.calls(), 2);
    assert_eq!(
        lines.take(),
        [
            "scene cache: shader-results off for this load: the shader worker is not the file the manager admitted"
        ]
    );
    assert_eq!(
        entries(base.path()).len(),
        1,
        "only the admitted worker's answer"
    );
}

#[test]
fn a_comparison_is_shared_by_scenes_with_their_own_images() {
    let base = tempfile::tempdir().unwrap();
    let cache = Arc::new(DiskCache::open_at(base.path(), CacheKind::ShaderResults).unwrap());
    let lines = Lines::default();
    let binary = Binary::new(b"\x7fELF worker");
    let first = project(false);
    let second = project(false);
    // The second scene shows its own image through the same rewritten shader.
    std::fs::rename(
        second.path().join("materials/source.tex"),
        second.path().join("materials/other.tex"),
    )
    .unwrap();
    std::fs::write(
        second.path().join("materials/source.json"),
        br#"{"passes":[{"shader":"genericimage2","textures":["other"]}]}"#,
    )
    .unwrap();

    let (_, worker) = load_cached(first.path(), &cache, &binary, &lines);
    assert!(worker.phases.into_inner().unwrap().contains("compare"));
    let (loaded, worker) = load_cached(second.path(), &cache, &binary, &lines);
    assert!(loaded.0.starts_with("Ok("), "{}", loaded.0);
    let phases = worker.phases.into_inner().unwrap();
    assert!(!phases.contains("compare"), "{phases:?}");
    assert_eq!(lines.take(), Vec::<String>::new());
}
