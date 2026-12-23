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
    protocol::{ErrorCode, Event, Inspect, Reply, Request, Status, Verdict},
};

use crate::{
    apply_truth::Sent,
    assign::{self, ApplyChoice, AssignError, Content},
    catalog::{
        compat,
        library::{self, Library},
        project::ProjectType,
        scan::{self, CatalogEntry},
    },
    link::InspectJob,
    outcome::{Outcome, Outcomes},
    playback::{self, Choices, Offer},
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
            kind: scan::engine_kind(entry, entries),
            preview: entry.meta.preview.as_deref(),
            tags: &entry.meta.tags,
            added: entry.added,
            usable: compat::static_verdict(entry, entries).is_usable(),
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
    /// Somebody else changed a monitor at the same moment.
    #[error("another program changed the wallpaper at the same moment; try again")]
    ChangedMeanwhile,
    /// The monitors cannot be addressed.
    #[error(transparent)]
    Assign(#[from] AssignError),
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
    dir: &Path,
    monitors: &Monitors,
) -> Result<Put, PutError> {
    let entry = find(library, dir)?;
    let job = InspectJob {
        project: entry.dir.clone(),
        dependencies: scan::dependencies_of(entry, &library.entries),
        assets: library::assets(&library.steam, prefs),
        output: None,
    };
    let Reply::Inspect(inspect) = client.request(job.request())? else {
        return Err(PutError::Answer);
    };
    // Before the change, so that no place among the subscribers means no change
    // either; after the check, so that the change starts from the state of now.
    let mut events = client.subscribe()?;
    let Some(Event::Snapshot { status, .. }) = events.next().transpose()? else {
        return Err(PutError::Answer);
    };
    let request = change(library, prefs, entry, monitors, &status, &inspect)?;
    let sent = Sent::of(&request).ok_or(PutError::Answer)?;
    let unknown = || sent.outputs().map(|name| (name.clone(), Outcome::Unknown));
    let revision = match client.request(request.clone()) {
        Ok(Reply::Accepted { revision, .. })
        | Err(ClientError::AcceptedPending { revision, .. }) => revision,
        // Sent, and nobody knows whether it arrived.
        Ok(_) | Err(ClientError::ResultLost { .. }) => return Ok(Put::new(unknown().collect())),
        Err(ClientError::Refused(error)) if error.code == ErrorCode::Conflict => {
            return Err(PutError::ChangedMeanwhile);
        }
        Err(error) => return Err(error.into()),
    };
    let outcomes = Outcomes::new(&request, revision, status).ok_or(PutError::Answer)?;
    Ok(Put::new(follow(events, outcomes)))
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

/// The change that puts `entry` on `monitors`, with the settings the window
/// keeps and drops for a wallpaper like `inspect` found.
fn change(
    library: &Library,
    prefs: &Prefs,
    entry: &CatalogEntry,
    monitors: &Monitors,
    status: &Status,
    inspect: &Inspect,
) -> Result<Request, PutError> {
    if let Verdict::Unsupported { reason, .. } = &inspect.verdict {
        return Err(PutError::Unusable(reason.clone()));
    }
    let outputs = match monitors {
        Monitors::Named(names) => {
            let known = |name: &String| status.outputs.iter().any(|output| output.name == *name);
            if let Some(stranger) = names.iter().find(|name| !known(name)) {
                return Err(PutError::NoMonitor(stranger.clone()));
            }
            names.clone()
        }
        Monitors::All => status
            .outputs
            .iter()
            .filter(|output| output.connected)
            .map(|output| output.name.clone())
            .collect(),
    };
    let choice = ApplyChoice::of(
        entry,
        &library.entries,
        library::assets(&library.steam, prefs),
        outputs,
        Some(Content::of(inspect)),
    );
    let mut request = assign::apply_request(Some(status), &choice)?;
    let offer = Offer::of(&inspect.capabilities.playback_rate);
    playback::fit_request(&mut request, &Choices::default(), &offer);
    Ok(request)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        catalog::steam::SteamLibraries,
        test_support::{TempDir, empty_status},
    };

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

    /// A preset goes over its base project on every connected monitor; the
    /// monitor's own settings stay, those of the old wallpaper go.
    #[test]
    fn a_wallpaper_is_put_as_the_window_puts_it() {
        let root = TempDir::new();
        let (library, prefs) = library(root.path(), &projects());
        let inspect: Inspect = serde_json::from_value(json!({
            "kind":"scene","title":"Zebra","verdict":{"type":"supported"},"properties":[],
            "capabilities":{
                "playback_rate":{"type":"supported","min":0.25,"max":2.0,"step":0.01},
                "audio":{"type":"supported"},
                "audio_reactive":{"type":"unsupported","reason":"no"},
                "pointer":{"type":"unsupported","reason":"no"},
                "shared":{"type":"supported"},
                "fit":{"type":"supported","modes":["cover"]}}
        }))
        .unwrap();
        let mut status = empty_status();
        status.outputs = serde_json::from_value(json!([
            {"name":"DP-1","connected":true,"stage":"active","enabled":true,
             "paused":{"manual":false,"automatic":false},"confirmed":null,
             "desired":{"output":"DP-1","project":"/w/old","fps":60,"pointer":false,
                "playback_rate":4.0,"properties":{"speed":{"type":"number","value":2.0}}},
             "last_failure":null,"recovery":null,"generation":null},
            {"name":"DP-2","connected":false,"stage":"stopped","enabled":false,
             "paused":{"manual":false,"automatic":false},"confirmed":null,"desired":null,
             "last_failure":null,"recovery":null,"generation":null}
        ]))
        .unwrap();
        let entry = find(&library, &root.path().join("200")).unwrap();
        let request = change(&library, &prefs, entry, &Monitors::All, &status, &inspect).unwrap();
        let request = serde_json::to_value(request).unwrap();
        let put = &request["assignments"]["DP-1"];
        assert_eq!(put["project"], json!(root.path().join("100")));
        assert_eq!(put["preset"], json!(root.path().join("200")));
        assert_eq!(
            (&put["fps"], &put["playback_rate"]),
            (&json!(60), &json!(2.0))
        );
        assert_eq!(
            (&put["pointer"], &put["properties"]),
            (&Value::Null, &Value::Null)
        );
        assert_eq!(request["assignments"].as_object().unwrap().len(), 1);
        assert_eq!(request["expected_assignment"]["DP-1"]["project"], "/w/old");

        let named = |name: &str| Monitors::Named(vec![name.to_owned()]);
        let away = change(&library, &prefs, entry, &named("DP-2"), &status, &inspect);
        assert!(away.is_ok(), "an unplugged monitor keeps a wallpaper too");
        let typo = change(&library, &prefs, entry, &named("DP-9"), &status, &inspect);
        assert!(matches!(typo, Err(PutError::NoMonitor(name)) if name == "DP-9"));

        let mut refused = inspect;
        refused.verdict = Verdict::Unsupported {
            code: "x".into(),
            reason: "broken scene".into(),
        };
        let error = change(&library, &prefs, entry, &Monitors::All, &status, &refused);
        assert!(matches!(error, Err(PutError::Unusable(reason)) if reason == "broken scene"));
        assert!(matches!(
            find(&library, Path::new("/elsewhere")),
            Err(PutError::NotInLibrary(_))
        ));
    }
}
