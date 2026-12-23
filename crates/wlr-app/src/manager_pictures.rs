//! Pictures of the wallpapers on screen for subscribers that ask for them
//! (decision `manager/pictures-in-the-subscription`).
//!
//! The state follows what the outputs show, not the commands that changed it:
//! every loop iteration compares the wallpaper on screen with the one its
//! picture was taken of. A start of the service, a return to a recent
//! wallpaper, a Shared process and a change of properties in place therefore
//! need no case of their own, and of several changes in a row only the last
//! gets a picture. While nobody asks, nothing is taken and no timer runs.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use wlr_control::protocol::{Event, Fit, Position, Stage as WireStage};

use super::{Assignment, Server, Stage, Ticket};
use crate::still::StillRequest;

/// How long a wallpaper stays on screen before its picture is taken: the
/// first frames are often a fade from black, and a run of changes ends here.
const SETTLE: Duration = Duration::from_secs(1);
/// Pictures of wallpapers no longer shown that stay on disk: a subscriber may
/// still show the one it had when a new one comes.
const SPARE: usize = 8;

/// What makes the picture of an assignment another picture.
#[derive(Debug, Clone, PartialEq)]
struct Subject {
    project: PathBuf,
    preset: Option<PathBuf>,
    properties: BTreeMap<String, wlr_content::PropertyValue>,
    fit: Fit,
    position: Position,
}

impl Subject {
    fn of(assignment: &Assignment) -> Self {
        Self {
            project: assignment.project.clone(),
            preset: assignment.preset.clone(),
            properties: assignment.properties.clone(),
            fit: assignment.fit.clone(),
            position: assignment.position,
        }
    }

    fn matches(&self, assignment: &Assignment) -> bool {
        self.project == assignment.project
            && self.preset == assignment.preset
            && self.properties == assignment.properties
            && self.fit == assignment.fit
            && self.position == assignment.position
    }

    /// The file of this subject's picture on `output`: another wallpaper gets
    /// another path, so a program that caches pictures by path sees the change.
    fn file_name(&self, output: &str) -> Result<String> {
        let identity = serde_json::to_vec(&(
            &self.project,
            &self.preset,
            &self.properties,
            &self.fit,
            &self.position,
        ))
        .context("naming the wallpaper's picture")?;
        let digest: String = Sha256::digest(identity)[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok(format!("{output}-{digest}.jpg"))
    }
}

/// The picture of what an output shows.
#[derive(Debug)]
enum Picture {
    Wanted,
    /// The display process was asked under this number.
    Asked {
        id: u64,
        path: PathBuf,
    },
    Saved(PathBuf),
    Failed(String),
}

/// What an output shows, by which process, since when, and its picture.
#[derive(Debug)]
struct Screen {
    subject: Subject,
    shower: Ticket,
    since: Instant,
    picture: Picture,
}

#[derive(Debug, Default)]
pub(super) struct Pictures {
    screens: BTreeMap<String, Screen>,
    /// The last request's number.
    last: u64,
    /// [`super::control::Hub::pictures_asked`] at the last look.
    asked: Option<u64>,
}

impl Pictures {
    /// Takes in the wallpapers on screen now, each with the process that
    /// shows it. An output that shows nothing for a while, unplugged or between
    /// two processes, keeps the picture it has until it shows another wallpaper.
    fn observe<'a>(&mut self, shown: impl Iterator<Item = (&'a Assignment, Ticket)>, now: Instant) {
        let mut names = BTreeSet::new();
        for (assignment, shower) in shown {
            names.insert(assignment.output.as_str());
            let known = self
                .screens
                .get_mut(&assignment.output)
                .filter(|screen| screen.subject.matches(assignment));
            if let Some(screen) = known {
                if screen.shower != shower {
                    // A new process of the same wallpaper: a picture already
                    // taken still holds, one the old process owes does not come.
                    screen.shower = shower;
                    if !matches!(screen.picture, Picture::Saved(_)) {
                        screen.picture = Picture::Wanted;
                        screen.since = now;
                    }
                }
                continue;
            }
            self.screens.insert(
                assignment.output.clone(),
                Screen {
                    subject: Subject::of(assignment),
                    shower,
                    since: now,
                    picture: Picture::Wanted,
                },
            );
        }
        self.screens.retain(|name, screen| {
            names.contains(name.as_str()) || matches!(screen.picture, Picture::Saved(_))
        });
    }

    /// Whether somebody wants pictures now, see
    /// [`super::control::Hub::pictures_asked`]. Whoever asks anew gets them
    /// anew where the file has gone meanwhile.
    fn want(&mut self, asked: Option<u64>) {
        if asked.is_some() && asked != self.asked {
            for screen in self.screens.values_mut() {
                if matches!(&screen.picture, Picture::Saved(path) if !path.exists()) {
                    screen.picture = Picture::Wanted;
                }
            }
        }
        self.asked = asked;
    }

    /// The pictures to ask for now, into `directory`.
    fn ask(&mut self, directory: &Path, now: Instant) -> Vec<StillRequest> {
        let mut requests = Vec::new();
        for (output, screen) in &mut self.screens {
            if !matches!(screen.picture, Picture::Wanted) || screen.since + SETTLE > now {
                continue;
            }
            match screen.subject.file_name(output) {
                Ok(name) => {
                    self.last += 1;
                    let path = directory.join(name);
                    screen.picture = Picture::Asked {
                        id: self.last,
                        path: path.clone(),
                    };
                    requests.push(StillRequest {
                        id: self.last,
                        output: output.clone(),
                        path,
                    });
                }
                Err(error) => screen.picture = Picture::Failed(format!("{error:#}")),
            }
        }
        requests
    }

    fn fail_due(&mut self, reason: &str, now: Instant) {
        for screen in self.screens.values_mut() {
            if matches!(screen.picture, Picture::Wanted) && screen.since + SETTLE <= now {
                screen.picture = Picture::Failed(reason.to_owned());
            }
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|deadline| deadline <= now)
    }

    /// When the next wallpaper has settled; `None` while nobody asks.
    fn deadline(&self) -> Option<Instant> {
        self.screens
            .values()
            .filter(|screen| self.asked.is_some() && matches!(screen.picture, Picture::Wanted))
            .map(|screen| screen.since + SETTLE)
            .min()
    }

    /// The display process answered request `id`; an answer to a request
    /// already given up changes nothing.
    fn answered(&mut self, id: u64, error: Option<String>) {
        let screen = self.screens.values_mut().find(
            |screen| matches!(&screen.picture, Picture::Asked { id: asked, .. } if *asked == id),
        );
        let Some(screen) = screen else { return };
        let Picture::Asked { path, .. } = std::mem::replace(&mut screen.picture, Picture::Wanted)
        else {
            unreachable!("just matched");
        };
        screen.picture = match error {
            None => Picture::Saved(path),
            Some(reason) => Picture::Failed(reason),
        };
        self.prune();
    }

    /// Removes the oldest files no screen refers to beyond [`SPARE`].
    fn prune(&self) {
        let used: BTreeSet<&Path> = self
            .screens
            .values()
            .filter_map(|screen| match &screen.picture {
                Picture::Saved(path) | Picture::Asked { path, .. } => Some(path.as_path()),
                Picture::Wanted | Picture::Failed(_) => None,
            })
            .collect();
        let Some(directory) = used.first().and_then(|path| path.parent()) else {
            return;
        };
        let mut spare: Vec<(SystemTime, PathBuf)> = fs::read_dir(directory)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                (
                    entry.metadata().and_then(|data| data.modified()),
                    entry.path(),
                )
            })
            .filter(|(_, path)| {
                path.extension().is_some_and(|kind| kind == "jpg") && !used.contains(path.as_path())
            })
            .map(|(modified, path)| (modified.unwrap_or(SystemTime::UNIX_EPOCH), path))
            .collect();
        spare.sort();
        spare.truncate(spare.len().saturating_sub(SPARE));
        for (_, path) in spare {
            if let Err(error) = fs::remove_file(&path) {
                eprintln!(
                    "removing an old wallpaper picture {}: {error}",
                    path.display()
                );
            }
        }
    }

    /// The `wallpaper-shown` event in force for each output.
    pub(super) fn shown(&self) -> BTreeMap<String, Event> {
        self.screens
            .iter()
            .filter_map(|(output, screen)| {
                let (picture, reason) = match &screen.picture {
                    Picture::Saved(path) => (Some(path.clone()), None),
                    Picture::Failed(reason) => (None, Some(crate::manager::wire_reason(reason))),
                    Picture::Wanted | Picture::Asked { .. } => return None,
                };
                let event = Event::WallpaperShown {
                    output: output.clone(),
                    project: screen.subject.project.clone(),
                    preset: screen.subject.preset.clone(),
                    picture,
                    reason,
                };
                Some((output.clone(), event))
            })
            .collect()
    }
}

/// The user's private picture directory. Opened for every request: it is in
/// the cache, which the user may empty at any time.
fn directory() -> Result<PathBuf> {
    use wlr_host_env::user_dirs::{Kind, Os, base_dir, open_private_dir};
    let base = base_dir(Os::CURRENT, Kind::Cache, &|name| std::env::var_os(name))
        .context("no user cache directory for wallpaper pictures")?;
    let below = Path::new("wallarium").join("stills");
    open_private_dir(&base, &below).context("opening the directory of wallpaper pictures")?;
    Ok(base.join(below))
}

impl Server {
    /// One pass of the pictures over what the outputs show now.
    pub(super) fn poll_pictures(&mut self) {
        let now = Instant::now();
        // Out of `self` while the rest of it is read; put back below.
        let mut pictures = std::mem::take(&mut self.pictures);
        let shown = self.state.outputs.iter().filter_map(|(name, output)| {
            let shower = match self.active.get(name) {
                Some(worker) => (worker.stage == Stage::Active && !worker.leaves_parked())
                    .then_some(worker.ticket),
                None => (self.group_output_wire_stage(name) == Some(WireStage::Active))
                    .then(|| self.group_ticket_of(name))
                    .flatten(),
            }?;
            Some((output.confirmed.as_ref()?, shower))
        });
        pictures.observe(shown, now);
        pictures.want(self.hub.as_ref().and_then(|hub| hub.pictures_asked()));
        let requests = if pictures.due(now) {
            match directory() {
                Ok(directory) => pictures.ask(&directory, now),
                Err(error) => {
                    pictures.fail_due(&format!("{error:#}"), now);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        self.pictures = pictures;
        for request in requests {
            if let Err(error) = self.send_still_request(&request) {
                self.pictures
                    .answered(request.id, Some(format!("{error:#}")));
            }
        }
    }

    pub(super) fn picture_deadline(&self) -> Option<Instant> {
        self.pictures.deadline()
    }

    /// A worker's `still` event.
    pub(super) fn on_worker_still(&mut self, event: &serde_json::Value) {
        match event["id"].as_u64() {
            Some(id) => {
                let error = event["error"].as_str().map(str::to_owned);
                if let Some(error) = &error {
                    eprintln!("manager: no picture of a wallpaper: {error}");
                }
                self.pictures.answered(id, error);
            }
            None => eprintln!("manager: a worker's picture answer has no id"),
        }
    }

    /// Asks the process that shows `request.output` for its picture.
    fn send_still_request(&mut self, request: &StillRequest) -> Result<()> {
        let worker = match self.active.get_mut(&request.output) {
            Some(worker) => worker,
            None => self
                .group_worker_of(&request.output)
                .context("no process shows the output")?,
        };
        worker
            .command_value(
                "save-still",
                "still",
                request.command(),
                Instant::now() + super::properties::PROPERTY_SEND,
            )
            .context("asking the wallpaper for its picture")
    }
}

#[cfg(test)]
#[path = "../tests/manager/pictures.rs"]
mod tests;
