//! Visible-crop identity over the local Steam corpus (decision `render/visible-crop-native-chains`).
//!
//! Every scene project is captured with the crop off and in poison mode
//! (cropped targets cleared to opaque magenta) for several output aspects and
//! times; the RGBA must match byte for byte. A difference is re-checked against
//! a second uncropped capture: a scene that differs from itself (wall-clock
//! scripts, unseeded randomness) is reported as nondeterministic, not failed.
//!
//! Ignored: needs Vulkan, the local workshop folder, Wallpaper Engine assets
//! and a shader worker. Environment:
//! - `WLR_SHADER_WORKER` (required), `WLR_SCRIPT_WORKER` (optional) — workers
//!   matching the binary under test;
//! - `WLR_CROP_BIN` — engine binary (default: this package's test build);
//! - `WLR_CROP_CORPUS`, `WLR_CROP_ASSETS` — workshop and assets folders;
//! - `WLR_CROP_ONLY` — comma-separated workshop ids;
//! - `WLR_CROP_JOBS` — parallel captures (default 3).
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, atomic::AtomicUsize, atomic::Ordering},
};

/// The user's wallpaper (21:9 scene on a 16:10 eDP): the full set.
const FOCUS: &str = "1888636115";
/// 16:10, 21:9, 16:9 and 9:16.
const SIZES: [[u32; 2]; 4] = [[640, 400], [840, 360], [640, 360], [360, 640]];
const TIMES: [&str; 2] = ["0", "7.7"];
const FOCUS_SIZES: [[u32; 2]; 5] = [[2880, 1800], [640, 400], [840, 360], [640, 360], [360, 640]];
const FOCUS_TIMES: [&str; 3] = ["0", "1.3", "7.7"];

fn home(path: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(path)
}

fn env_path(name: &str, default: impl FnOnce() -> PathBuf) -> PathBuf {
    std::env::var_os(name).map_or_else(default, PathBuf::from)
}

struct Case {
    project: PathBuf,
    id: String,
    size: [u32; 2],
    time: &'static str,
}

enum Outcome {
    /// Identical; `engaged` when the poison capture really cropped a chain.
    Same {
        engaged: bool,
    },
    /// Both modes fail to capture (unsupported scene): nothing to compare.
    Unsupported,
    Nondeterministic,
    Different(String),
}

struct Capture<'a> {
    bin: &'a Path,
    assets: &'a Path,
    shader_worker: &'a Path,
    script_worker: Option<&'a Path>,
    out: &'a Path,
}

impl Capture<'_> {
    /// Captured RGBA and whether the capture reported a cropped chain.
    fn run(&self, case: &Case, mode: &str, tag: &str) -> Result<(Vec<u8>, bool), String> {
        let png = self.out.join(format!(
            "{}-{}x{}-{}-{tag}.png",
            case.id, case.size[0], case.size[1], case.time
        ));
        let mut command = Command::new(self.bin);
        command
            .arg("capture")
            .arg(&case.project)
            .arg("--assets")
            .arg(self.assets)
            .arg("--shader-worker")
            .arg(self.shader_worker)
            .arg("--output")
            .arg(&png)
            .args(["--time", case.time])
            .args(["--size", &format!("{}x{}", case.size[0], case.size[1])])
            .env("WLR_RENDER_VISIBLE_CROP", mode);
        if let Some(worker) = self.script_worker {
            command.arg("--script-worker").arg(worker);
        }
        let output = command.output().map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr)
                .lines()
                .last()
                .unwrap_or("capture failed")
                .to_owned());
        }
        let engaged = String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line == "visible-crop engaged=true");
        let pixels = image::open(&png)
            .map_err(|error| error.to_string())?
            .into_rgba8()
            .into_raw();
        std::fs::remove_file(&png).ok();
        Ok((pixels, engaged))
    }

    fn check(&self, case: &Case) -> Outcome {
        let (whole, cropped) = (
            self.run(case, "off", "off"),
            self.run(case, "poison", "poison"),
        );
        match (whole, cropped) {
            (Err(_), Err(_)) => Outcome::Unsupported,
            (Ok(_), Err(error)) | (Err(error), Ok(_)) => {
                Outcome::Different(format!("only one mode captured: {error}"))
            }
            (Ok((whole, _)), Ok((cropped, engaged))) if whole == cropped => {
                Outcome::Same { engaged }
            }
            (Ok((whole, _)), Ok((cropped, _))) => match self.run(case, "off", "again") {
                Ok((again, _)) if again != whole => Outcome::Nondeterministic,
                _ => {
                    let differing = whole
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(cropped.as_chunks::<4>().0.iter())
                        .filter(|(a, b)| a != b)
                        .count();
                    Outcome::Different(format!("{differing} differing pixels"))
                }
            },
        }
    }
}

fn scene_projects(root: &Path) -> Vec<(String, PathBuf)> {
    let only: Option<Vec<String>> = std::env::var("WLR_CROP_ONLY")
        .ok()
        .map(|list| list.split(',').map(str::to_owned).collect());
    let mut projects: Vec<_> = std::fs::read_dir(root)
        .expect("corpus folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter_map(|path| {
            let id = path.file_name()?.to_str()?.to_owned();
            let project = std::fs::read_to_string(path.join("project.json")).ok()?;
            let kind = serde_json::from_str::<serde_json::Value>(&project)
                .ok()?
                .get("type")
                .and_then(serde_json::Value::as_str)
                .map(str::to_ascii_lowercase);
            (kind.as_deref() == Some("scene")).then_some((id, path))
        })
        .filter(|(id, _)| only.as_ref().is_none_or(|only| only.contains(id)))
        .collect();
    projects.sort();
    projects
}

#[test]
#[ignore = "Vulkan, local Steam corpus, WE assets and WLR_SHADER_WORKER; minutes of captures"]
fn corpus_captures_are_identical_with_the_crop() {
    let bin = env_path("WLR_CROP_BIN", || {
        PathBuf::from(env!("CARGO_BIN_EXE_wallarium"))
    });
    let corpus = env_path("WLR_CROP_CORPUS", || {
        home(".local/share/Steam/steamapps/workshop/content/431960")
    });
    let assets = env_path("WLR_CROP_ASSETS", || {
        home(".local/share/Steam/steamapps/common/wallpaper_engine/assets")
    });
    let shader_worker =
        PathBuf::from(std::env::var_os("WLR_SHADER_WORKER").expect("WLR_SHADER_WORKER"));
    let script_worker = std::env::var_os("WLR_SCRIPT_WORKER").map(PathBuf::from);
    let jobs: usize = std::env::var("WLR_CROP_JOBS")
        .ok()
        .and_then(|jobs| jobs.parse().ok())
        .unwrap_or(3);
    let out = std::env::temp_dir().join(format!("wlr-crop-corpus-{}", std::process::id()));
    std::fs::create_dir_all(&out).expect("capture folder");
    let mut cases = Vec::new();
    for (id, project) in scene_projects(&corpus) {
        let (sizes, times): (&[[u32; 2]], &[&'static str]) = if id == FOCUS {
            (&FOCUS_SIZES, &FOCUS_TIMES)
        } else {
            (&SIZES, &TIMES)
        };
        for &time in times {
            for &size in sizes {
                cases.push(Case {
                    project: project.clone(),
                    id: id.clone(),
                    size,
                    time,
                });
            }
        }
    }
    assert!(
        !cases.is_empty(),
        "no scene projects in {}",
        corpus.display()
    );
    let capture = Capture {
        bin: &bin,
        assets: &assets,
        shader_worker: &shader_worker,
        script_worker: script_worker.as_deref(),
        out: &out,
    };
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(index) else { break };
                    let outcome = capture.check(case);
                    results
                        .lock()
                        .expect("no capture thread panics while holding the results")
                        .push((index, outcome));
                }
            });
        }
    });
    let results = results.into_inner().expect("capture threads joined");
    let (mut same, mut unsupported, mut nondeterministic) = (0, 0, Vec::new());
    let mut failures = Vec::new();
    let mut focus_same = 0;
    let (mut engaged_cases, mut focus_engaged) = (0, 0);
    for (index, outcome) in &results {
        let case = &cases[*index];
        let label = format!(
            "{} {}x{} t={}",
            case.id, case.size[0], case.size[1], case.time
        );
        match outcome {
            Outcome::Same { engaged } => {
                same += 1;
                focus_same += usize::from(case.id == FOCUS);
                engaged_cases += usize::from(*engaged);
                focus_engaged += usize::from(*engaged && case.id == FOCUS);
            }
            Outcome::Unsupported => unsupported += 1,
            Outcome::Nondeterministic => nondeterministic.push(label),
            Outcome::Different(reason) => failures.push(format!("{label}: {reason}")),
        }
    }
    nondeterministic.sort();
    failures.sort();
    eprintln!(
        "visible crop corpus: {} cases, {same} identical ({focus_same} of {FOCUS}), \
         crop engaged in {engaged_cases} of them ({focus_engaged} of {FOCUS}), \
         {unsupported} unsupported, {} nondeterministic",
        cases.len(),
        nondeterministic.len()
    );
    for label in &nondeterministic {
        eprintln!("  nondeterministic: {label}");
    }
    std::fs::remove_dir_all(&out).ok();
    assert!(
        failures.is_empty(),
        "crop differences:\n{}",
        failures.join("\n")
    );
    assert!(same > 0, "nothing was compared");
    assert!(
        engaged_cases > 0,
        "the crop never engaged: the comparison proves nothing"
    );
}
