//! The picker without its window, for desktop shells and scripts (decision
//! `gui/picker-commands-without-a-window`): the catalog as JSON, and one
//! wallpaper put on monitors exactly as the window puts it.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde::Serialize;
use wlr_control::{
    client::{Client, ClientError, Subscription},
    protocol::{
        Assignment, ErrorBody, ErrorCode, Event, Inspect, MonitorsChange, OutputStatus, Reply,
        Request, SettingsChange, Status, Verdict,
    },
};
use wlr_host_env::wallpapers::Places;

use crate::{
    apply_truth::Sent,
    catalog::{
        compat,
        library::{self, Library},
        project::ProjectType,
        scan::{self, CatalogEntry},
    },
    link::InspectJob,
    outcome::{Outcome, Outcomes},
    prefs::Prefs,
};

/// Version of the JSON of [`list`].
const LIST_VERSION: u32 = 1;
/// Version of the JSON of [`put`].
const PUT_VERSION: u32 = 1;

/// The catalog as `--list` prints it.
#[derive(Debug, Serialize)]
pub struct Listing<'a> {
    version: u32,
    wallpapers: Vec<Listed<'a>>,
}

#[derive(Debug, Serialize)]
struct Listed<'a> {
    /// What `--put` takes: the project (or preset) directory.
    dir: &'a Path,
    title: &'a str,
    /// Kind of the wallpaper, a preset's being its base project's.
    kind: ProjectType,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<&'a Path>,
    tags: &'a [String],
    /// Seconds since the epoch.
    added: u64,
    /// `false`: known from the project alone that the engine cannot show it.
    usable: bool,
}

/// The catalog, by title.
pub fn list(library: &Library) -> Listing<'_> {
    let entries = &library.entries;
    let mut wallpapers: Vec<Listed<'_>> = entries
        .iter()
        .map(|entry| Listed {
            dir: &entry.dir,
            title: &entry.meta.title,
            kind: scan::engine_kind(entry),
            preview: entry.meta.preview.as_deref(),
            tags: &entry.meta.tags,
            added: entry.added,
            usable: compat::static_verdict(entry).is_usable(),
        })
        .collect();
    wallpapers.sort_by_cached_key(|listed| (listed.title.to_lowercase(), listed.dir));
    Listing {
        version: LIST_VERSION,
        wallpapers,
    }
}

/// Where `--put` puts the wallpaper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Monitors {
    /// These outputs.
    Named(Vec<String>),
    /// Every connected one.
    All,
}

/// Why a wallpaper was not put on the monitors.
#[derive(Debug, thiserror::Error)]
pub enum PutError {
    /// The catalog has no such directory.
    #[error("no wallpaper in the library at {0:?}")]
    NotInLibrary(PathBuf),
    /// The engine cannot show it.
    #[error("the engine cannot show this wallpaper: {0}")]
    Unusable(String),
    /// The manager has never seen such a monitor.
    #[error("no monitor is called {0:?}")]
    NoMonitor(String),
    /// No monitor to put it on.
    #[error("no output selected")]
    NoMonitors,
    /// The settings file has no way to name this directory.
    #[error(
        "the settings file cannot name the directory {0:?}: rename it without control characters"
    )]
    Nameless(PathBuf),
    /// The settings do not take the change.
    #[error("{0}")]
    Settings(String),
    /// The service did not answer or refused.
    #[error(transparent)]
    Client(#[from] ClientError),
    /// The service answered something else.
    #[error("unexpected answer of the wallpaper service")]
    Answer,
}

/// How long `--put` waits for the outcome of an accepted change.
const OUTCOME_LIMIT: Duration = Duration::from_secs(90);

/// What `--put` prints: how the change ended on every monitor.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Put {
    version: u32,
    outputs: Vec<PutOutput>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct PutOutput {
    name: String,
    #[serde(flatten)]
    outcome: Outcome,
}

impl Put {
    fn new(outcomes: BTreeMap<String, Outcome>) -> Self {
        Self {
            version: PUT_VERSION,
            outputs: outcomes
                .into_iter()
                .map(|(name, outcome)| PutOutput { name, outcome })
                .collect(),
        }
    }

    /// Whether every monitor keeps the wallpaper as asked.
    pub fn is_done(&self) -> bool {
        self.outputs.iter().all(|output| output.outcome.is_done())
    }
}

/// Puts the wallpaper at `dir` on `monitors` and waits for the outcome: the
/// engine checks it, then one change goes to all of them. The change goes on
/// when nobody waits for it any more.
///
/// # Errors
/// Nothing was changed, see [`PutError`].
pub fn put(
    client: &Client,
    library: &Library,
    prefs: &Prefs,
    home: Option<&Path>,
    dir: &Path,
    monitors: &Monitors,
) -> Result<Put, PutError> {
    let entry = find(library, dir)?;
    let name = file_name(library, prefs, home, &entry.dir)?;
    let job = InspectJob {
        project: entry.dir.clone(),
        dependencies: scan::dependencies_of(entry),
        assets: library::assets(&library.steam, prefs),
        output: None,
    };
    let Reply::Inspect(inspect) = client.request(job.request())? else {
        return Err(PutError::Answer);
    };
    usable(&inspect)?;
    // Before the change, so that no place among the subscribers means no change
    // either; after the check, so that the monitors are those of now.
    let mut events = client.subscribe()?;
    let Some(Event::Snapshot { status, .. }) = events.next().transpose()? else {
        return Err(PutError::Answer);
    };
    let outputs = chosen(monitors, &status)?;
    let assignments: Vec<_> = outputs
        .iter()
        .map(|output| Assignment::new(output, &entry.dir))
        .collect();
    let wanted = Sent::wanted(&assignments);
    let request = Request::Change(choice(name, outputs.clone()));
    let outcomes = match client.request(request) {
        Ok(Reply::Changed {
            revision,
            outputs: touched,
            status,
            ..
        }) => Outcomes::new(&wanted, &touched, revision, status),
        // Accepted, and what the service made of it has to be asked for.
        Err(ClientError::AcceptedPending { revision, .. }) => {
            match client.request(Request::Status {}) {
                Ok(Reply::Status(status)) if holds(&status, revision, &outputs, &entry.dir) => {
                    Outcomes::new(&wanted, &outputs, revision, status)
                }
                _ => return Ok(unknown(outputs)),
            }
        }
        // Sent, and nobody knows whether it arrived.
        Ok(_) | Err(ClientError::ResultLost { .. }) => return Ok(unknown(outputs)),
        Err(ClientError::Refused(error)) => return Err(refused(error)),
        Err(error) => return Err(error.into()),
    };
    Ok(Put::new(follow(events, outcomes)))
}

fn unknown(outputs: Vec<String>) -> Put {
    let outcomes = outputs.into_iter().map(|name| (name, Outcome::Unknown));
    Put::new(outcomes.collect())
}

/// Whether `status` shows the change accepted at `revision`, and nobody else's
/// after it: the wallpaper in `dir` is wanted on all of `outputs`.
fn holds(status: &Status, revision: u64, outputs: &[String], dir: &Path) -> bool {
    let is_dir = |path: &Path| match (path.canonicalize(), dir.canonicalize()) {
        (Ok(path), Ok(dir)) => path == dir,
        _ => path == dir,
    };
    let wants = |output: &OutputStatus| {
        let desired = output.desired.as_ref();
        desired.is_some_and(|desired| is_dir(desired.preset.as_ref().unwrap_or(&desired.project)))
    };
    status.revision >= revision
        && outputs
            .iter()
            .all(|name| status.outputs.iter().any(|o| o.name == *name && wants(o)))
}

/// A refusal in words that say what to do. The service names the reason, and
/// the settings file is nothing `--put` can correct.
fn refused(error: ErrorBody) -> PutError {
    let what = match error.code {
        ErrorCode::ChangeRefused => {
            let keys: Vec<_> = error
                .refused
                .iter()
                .map(|refused| format!("{} ({})", refused.key, refused.code))
                .collect();
            format!(
                "the settings do not take this wallpaper: {}",
                keys.join(", ")
            )
        }
        ErrorCode::ConfigInvalid => format!(
            "there is a mistake in the settings file, so nothing in it is changed: {}. \
             \"wallarium config check\" explains every mistake; correct the file and try again",
            error.message
        ),
        ErrorCode::ConfigReadOnly => format!(
            "the settings file is read-only: {}. Change the wallpaper in the file itself",
            error.message
        ),
        _ => return ClientError::Refused(error).into(),
    };
    PutError::Settings(what)
}

/// Reads `events` until every monitor has its outcome, the service goes away
/// or [`OUTCOME_LIMIT`] is over.
fn follow(events: Subscription, mut outcomes: Outcomes) -> BTreeMap<String, Outcome> {
    let (sender, received) = mpsc::channel();
    // Ends with the process: only its reads know no deadline.
    std::thread::spawn(move || {
        for event in events.map_while(Result::ok) {
            if sender.send(event).is_err() {
                return;
            }
        }
    });
    let deadline = Instant::now() + OUTCOME_LIMIT;
    while !outcomes.is_finished() {
        let left = deadline.saturating_duration_since(Instant::now());
        match received.recv_timeout(left) {
            Ok(event) => outcomes.event(event),
            Err(_) => break,
        }
    }
    outcomes.finish()
}

fn find<'a>(library: &'a Library, dir: &Path) -> Result<&'a CatalogEntry, PutError> {
    library
        .entries
        .iter()
        .find(|entry| entry.dir == dir)
        .ok_or_else(|| PutError::NotInLibrary(dir.to_owned()))
}

/// How the settings file calls the wallpaper in `dir`.
fn file_name(
    library: &Library,
    prefs: &Prefs,
    home: Option<&Path>,
    dir: &Path,
) -> Result<String, PutError> {
    let places = Places {
        steam: &library.steam,
        folders: &prefs.library_folders,
        home,
    };
    places
        .name_of(dir)
        .ok_or_else(|| PutError::Nameless(dir.to_owned()))
}

fn usable(inspect: &Inspect) -> Result<(), PutError> {
    match &inspect.verdict {
        Verdict::Unsupported { reason, .. } => Err(PutError::Unusable(reason.clone())),
        _ => Ok(()),
    }
}

/// The monitors to put it on, each once.
fn chosen(monitors: &Monitors, status: &Status) -> Result<Vec<String>, PutError> {
    let mut outputs = Vec::new();
    match monitors {
        Monitors::Named(names) => {
            for name in names {
                if !status.outputs.iter().any(|output| output.name == *name) {
                    return Err(PutError::NoMonitor(name.clone()));
                }
                if !outputs.contains(name) {
                    outputs.push(name.clone());
                }
            }
        }
        Monitors::All => {
            let connected = status.outputs.iter().filter(|output| output.connected);
            outputs.extend(connected.map(|output| output.name.clone()));
        }
    }
    if outputs.is_empty() {
        return Err(PutError::NoMonitors);
    }
    Ok(outputs)
}

/// The wallpaper called `name` on `outputs`. Everything else stays with the
/// service: a wallpaper has its settings and a monitor has its own.
fn choice(name: String, outputs: Vec<String>) -> SettingsChange {
    SettingsChange {
        monitors: vec![MonitorsChange {
            outputs,
            set: BTreeMap::from([("wallpaper".to_owned(), name.into())]),
        }],
        ..SettingsChange::default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use wlr_host_env::steam::SteamLibraries;

    use super::*;
    use crate::test_support::{TempDir, empty_status};

    /// A library of project directories written to disk and scanned.
    fn library(root: &Path, projects: &[(&str, Value)]) -> (Library, Prefs) {
        for (name, project) in projects {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("project.json"), project.to_string()).unwrap();
        }
        let mut prefs = Prefs::default();
        assert!(prefs.add_folder(root.to_owned()));
        let library = library::read(&prefs, None, None);
        assert_eq!(library.steam, SteamLibraries::default());
        (library, prefs)
    }

    fn projects() -> [(&'static str, Value); 3] {
        [
            (
                "100",
                json!({"type":"scene","title":"Zebra","file":"scene.json","workshopid":"100"}),
            ),
            (
                "200",
                json!({"title":"aurora preset","dependency":"100","preset":{}}),
            ),
            (
                "300",
                json!({"type":"application","title":"Player","file":"a.exe"}),
            ),
        ]
    }

    /// What `docs/user/control-socket.md` promises to other programs.
    #[test]
    fn the_promised_output_keeps_its_names() {
        let root = TempDir::new();
        let project = json!({"type":"scene","title":"Rain","file":"scene.json","preview":"p.gif"});
        std::fs::create_dir_all(root.path().join("1")).unwrap();
        std::fs::write(root.path().join("1/p.gif"), "GIF89a").unwrap();
        let (library, _) = library(root.path(), &[("1", project)]);
        let listed = serde_json::to_value(list(&library)).unwrap();
        assert_eq!(listed["version"], 1);
        let row = &listed["wallpapers"][0];
        assert_eq!(row["dir"], json!(root.path().join("1")));
        assert_eq!(row["title"], "Rain");
        assert_eq!(row["kind"], "scene");
        assert_eq!(row["preview"], json!(root.path().join("1/p.gif")));
        assert_eq!(row["usable"], true);
        let failed = Outcome::Failed {
            message: "no such shader".into(),
        };
        let put = |second| {
            Put::new(BTreeMap::from([
                ("DP-1".to_owned(), Outcome::Shown),
                ("DP-2".to_owned(), second),
            ]))
        };
        assert_eq!(
            serde_json::to_value(put(failed.clone())).unwrap(),
            json!({"version":1,"outputs":[{"name":"DP-1","outcome":"shown"},
                {"name":"DP-2","outcome":"failed","message":"no such shader"}]})
        );
        assert!(put(Outcome::Saved).is_done());
        for outcome in [failed, Outcome::Replaced, Outcome::Unknown] {
            assert!(!put(outcome.clone()).is_done(), "{outcome:?}");
        }
    }

    #[test]
    fn the_list_names_titles_kinds_and_what_cannot_run() {
        let root = TempDir::new();
        let (library, _) = library(root.path(), &projects());
        let listed = serde_json::to_value(list(&library)).unwrap();
        assert_eq!(listed["version"], 1);
        let rows: Vec<Value> = listed["wallpapers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| json!([row["title"], row["kind"], row["usable"]]))
            .collect();
        assert_eq!(
            rows,
            [
                json!(["aurora preset", "scene", true]),
                json!(["Player", "application", false]),
                json!(["Zebra", "scene", true]),
            ]
        );
        assert_eq!(
            listed["wallpapers"][2]["dir"],
            json!(root.path().join("100"))
        );
    }

    fn monitors() -> Status {
        let mut status = empty_status();
        status.revision = 7;
        status.outputs = serde_json::from_value(json!([
            {"name":"DP-1","connected":true,"stage":"active","enabled":true,
             "paused":{"manual":false,"automatic":false},"confirmed":null,
             "desired":{"output":"DP-1","project":"/w/100"},
             "last_failure":null,"recovery":null,"generation":null},
            {"name":"DP-2","connected":false,"stage":"stopped","enabled":false,
             "paused":{"manual":false,"automatic":false},"confirmed":null,"desired":null,
             "last_failure":null,"recovery":null,"generation":null}
        ]))
        .unwrap();
        status
    }

    /// One change names the wallpaper as the settings file does, and nothing but
    /// the wallpaper: the settings of a monitor stay, those of a wallpaper are
    /// its own.
    #[test]
    fn a_wallpaper_is_put_by_its_name_in_the_settings_file() {
        let root = TempDir::new();
        let mut projects = projects().to_vec();
        projects.push(("aurora", json!({"type":"web","title":"A","file":"i.html"})));
        let (library, prefs) = library(root.path(), &projects);
        let name = |dir: &str| {
            let entry = find(&library, &root.path().join(dir)).unwrap();
            file_name(&library, &prefs, None, &entry.dir).unwrap()
        };
        assert_eq!(name("200"), "200", "a preset has one name, its own");
        assert_eq!(name("aurora"), "aurora");

        let outputs = chosen(&Monitors::All, &monitors()).unwrap();
        let request = Request::Change(choice(name("200"), outputs));
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"change","monitors":[
                {"outputs":["DP-1"],"set":{"wallpaper":"200"}}]})
        );
        let elsewhere = Path::new("relative");
        assert!(matches!(
            file_name(&library, &prefs, None, elsewhere),
            Err(PutError::Nameless(_))
        ));
        assert!(matches!(
            find(&library, Path::new("/elsewhere")),
            Err(PutError::NotInLibrary(_))
        ));
    }

    #[test]
    fn monitors_are_known_and_named_once() {
        let named = |names: &[&str]| {
            let names = names.iter().map(|name| (*name).to_owned()).collect();
            chosen(&Monitors::Named(names), &monitors())
        };
        assert_eq!(
            named(&["DP-2", "DP-1", "DP-2"]).unwrap(),
            ["DP-2", "DP-1"],
            "an unplugged monitor keeps a wallpaper too"
        );
        let typo = named(&["DP-1", "DP-9"]);
        assert!(matches!(typo, Err(PutError::NoMonitor(name)) if name == "DP-9"));
        let none = chosen(&Monitors::All, &empty_status());
        assert!(matches!(none, Err(PutError::NoMonitors)));
    }

    /// A lost reply is made up from a state only while the state is ours.
    #[test]
    fn somebody_elses_wallpaper_is_not_taken_for_ours() {
        let one = ["DP-1".to_owned()];
        let ours = Path::new("/w/100");
        assert!(holds(&monitors(), 7, &one, ours));
        assert!(!holds(&monitors(), 8, &one, ours), "not there yet");
        assert!(!holds(&monitors(), 7, &one, Path::new("/w/200")));
        assert!(!holds(&monitors(), 7, &["DP-2".to_owned()], ours));
    }

    #[test]
    fn a_refusal_names_the_key_and_the_way_out() {
        let error = |code, refused: Value| -> ErrorBody {
            let mut body = json!({"code":code,"message":"line 3"});
            if !refused.is_null() {
                body["refused"] = refused;
            }
            serde_json::from_value(body).unwrap()
        };
        let keys = json!([{"key":"monitor.DP-1.wallpaper","code":"wrong-value"}]);
        let text = refused(error("change-refused", keys)).to_string();
        assert!(
            text.contains("monitor.DP-1.wallpaper (wrong-value)"),
            "{text}"
        );
        let text = refused(error("config-invalid", Value::Null)).to_string();
        assert!(
            text.contains("line 3") && text.contains("config check"),
            "{text}"
        );
        let text = refused(error("config-read-only", Value::Null)).to_string();
        assert!(text.contains("read-only"), "{text}");
        let text = refused(error("terminating", Value::Null)).to_string();
        assert_eq!(text, "manager refused the request: terminating: line 3");
    }

    #[test]
    fn an_engine_that_cannot_show_it_says_why() {
        let inspect: Inspect = serde_json::from_value(json!({
            "kind":"scene","title":"Zebra","properties":[],
            "verdict":{"type":"unsupported","code":"x","reason":"broken scene"},
            "capabilities":{
                "playback_rate":{"type":"supported","min":0.25,"max":2.0,"step":0.01},
                "audio":{"type":"supported"},
                "audio_reactive":{"type":"unsupported","reason":"no"},
                "pointer":{"type":"unsupported","reason":"no"},
                "shared":{"type":"supported"},
                "fit":{"type":"supported","modes":["cover"]}}
        }))
        .unwrap();
        assert!(
            matches!(usable(&inspect), Err(PutError::Unusable(reason)) if reason == "broken scene")
        );
    }
}
