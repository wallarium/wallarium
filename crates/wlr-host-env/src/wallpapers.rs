//! The directory of a wallpaper that is named, not located: by its Workshop
//! number, by a folder name or by a path. A settings file names wallpapers this
//! way, because the same name works on every machine; a preset names its base
//! project by number (decision `architecture/one-settings-file`).
//!
//! Only the known places are asked for the one directory. Nothing is listed
//! and no project is read: a catalogue of everything is the application's.

use std::path::{Component, Path, PathBuf};

use crate::steam::{SourceKind, SteamLibraries};

/// How a wallpaper is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Name<'a> {
    /// Workshop number.
    Workshop(u64),
    /// Name of a folder: one path component.
    Folder(&'a str),
    /// A path from the home directory (`~/…`) or an absolute one.
    Path(&'a str),
}

/// Where wallpapers may be on this machine.
#[derive(Debug, Clone, Copy)]
pub struct Places<'a> {
    /// Steam libraries.
    pub steam: &'a SteamLibraries,
    /// The person's own folders with wallpapers, in their order.
    pub folders: &'a [PathBuf],
    /// The home directory, for a path from `~/`.
    pub home: Option<&'a Path>,
}

/// Why no directory was found.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Missing {
    /// The name cannot be a wallpaper: empty, with a separator or `..` in a
    /// folder name, or a relative path.
    #[error("not a wallpaper name")]
    BadName,
    /// None of these directories is a wallpaper.
    #[error("{}", not_found(.0))]
    NotFound(Vec<PathBuf>),
}

fn not_found(asked: &[PathBuf]) -> String {
    if asked.is_empty() {
        return "there is no Steam library and no folder with wallpapers to look in".to_owned();
    }
    let asked: Vec<_> = asked.iter().map(|dir| dir.display().to_string()).collect();
    format!("no wallpaper in {}", asked.join(", "))
}

impl Places<'_> {
    /// The directory of the wallpaper called `name`: the first of these that
    /// holds a `project.json`.
    /// - A number: `<library>/steamapps/workshop/content/431960/<number>` in
    ///   every Steam library, then as a folder of that name.
    /// - A folder name: `<folder>/<name>`, or the own folder itself if it is
    ///   called so, then `myprojects/<name>` of every Steam library.
    /// - A path: that directory.
    ///
    /// # Errors
    ///
    /// [`Missing`], with the places asked.
    pub fn find(&self, name: Name<'_>) -> Result<PathBuf, Missing> {
        let asked: Vec<PathBuf> = match name {
            Name::Workshop(number) => {
                let name = number.to_string();
                let workshop = self.steam.dirs(SourceKind::Workshop);
                let mut asked: Vec<_> = workshop.map(|dir| dir.join(&name)).collect();
                asked.extend(self.folders_called(&name));
                asked
            }
            Name::Folder(name) if is_one_component(name) => self.folders_called(name).collect(),
            Name::Folder(_) => return Err(Missing::BadName),
            Name::Path(path) => vec![self.absolute(path).ok_or(Missing::BadName)?],
        };
        match asked.iter().find(|dir| dir.join("project.json").is_file()) {
            Some(found) => Ok(found.clone()),
            None => Err(Missing::NotFound(asked)),
        }
    }

    /// The directory of the wallpaper a preset changes, by the `dependency` of
    /// its `project.json`: a Workshop number, spelled plainly. The one rule for
    /// the application and the service; a folder name there would mean another
    /// wallpaper on another machine.
    pub fn base(&self, dependency: &str) -> Option<PathBuf> {
        let number = dependency.parse::<u64>().ok()?;
        if number.to_string() != dependency {
            return None;
        }
        self.find(Name::Workshop(number)).ok()
    }

    /// What to call the wallpaper in `directory`, so that [`Self::find`] leads
    /// back to it: its Workshop number, its folder name, or else its path, from
    /// `~/` where that is possible. `None`: a settings file has no name for it
    /// (a relative path, not Unicode, a control character).
    ///
    /// A copy of a Workshop item in a second library has the number too: it is
    /// the same wallpaper.
    pub fn name_of(&self, directory: &Path) -> Option<String> {
        let written = |path: &Path| {
            let text = path.to_str()?;
            (!text.contains(char::is_control)).then(|| text.to_owned())
        };
        if let Some(name) = directory.file_name().map(Path::new).and_then(written) {
            let number = name.parse().ok().filter(|id: &u64| id.to_string() == name);
            let workshop = |id| {
                let mut dirs = self.steam.dirs(SourceKind::Workshop);
                id != 0 && dirs.any(|dir| same(&dir.join(&name), directory))
            };
            let leads_back = match number {
                Some(id) if workshop(id) => true,
                Some(0) => false,
                Some(id) => self.leads_to(Name::Workshop(id), directory),
                // The file means the absence of a wallpaper by the first and has
                // no folders called by the others.
                None if name == "none" || name == "~" || name.trim().is_empty() => false,
                None => self.leads_to(Name::Folder(&name), directory),
            };
            if leads_back {
                return Some(name);
            }
        }
        if !directory.is_absolute() {
            return None;
        }
        match self.home.and_then(|home| directory.strip_prefix(home).ok()) {
            Some(rest) if rest != Path::new("") => Some(format!("~/{}", written(rest)?)),
            _ => written(directory),
        }
    }

    fn leads_to(&self, name: Name<'_>, directory: &Path) -> bool {
        self.find(name).is_ok_and(|found| same(&found, directory))
    }

    /// Where a project folder called `name` may be. An own folder can be one
    /// project rather than hold several.
    fn folders_called(&self, name: &str) -> impl Iterator<Item = PathBuf> {
        let own = self.folders.iter().flat_map(move |folder| {
            let itself = folder.file_name().is_some_and(|own| own == name);
            [Some(folder.join(name)), itself.then(|| folder.clone())]
        });
        let my_projects = self.steam.dirs(SourceKind::MyProjects);
        own.flatten()
            .chain(my_projects.map(move |dir| dir.join(name)))
    }

    fn absolute(&self, path: &str) -> Option<PathBuf> {
        let path = match path.strip_prefix("~/") {
            Some(rest) => self.home?.join(rest),
            None => PathBuf::from(path),
        };
        path.is_absolute().then_some(path)
    }
}

/// Whether both paths lead to one directory that is there.
fn same(a: &Path, b: &Path) -> bool {
    a.canonicalize()
        .is_ok_and(|a| b.canonicalize().is_ok_and(|b| a == b))
}

/// Whether `name` stays directly inside the folder it is joined to. Both
/// separators are refused on every system: a name means the same everywhere.
fn is_one_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(only)) if only == name)
        && components.next().is_none()
        && !name.contains(['/', '\\', '\0'])
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::steam::discover;

    struct Machine {
        root: tempfile::TempDir,
        steam: SteamLibraries,
        folders: Vec<PathBuf>,
    }

    impl Machine {
        /// Two Steam libraries and two own folders, with a project in each of `projects`.
        fn with(projects: &[&str]) -> Self {
            let root = tempfile::tempdir().expect("temp dir");
            let libraries = ["steam1", "steam2"].map(|name| root.path().join(name));
            for library in &libraries {
                for dir in [
                    "steamapps/workshop/content/431960",
                    "steamapps/common/wallpaper_engine/projects/myprojects",
                ] {
                    fs::create_dir_all(library.join(dir)).expect("mkdir");
                }
            }
            for project in projects {
                let dir = root.path().join(project);
                fs::create_dir_all(&dir).expect("mkdir");
                fs::write(dir.join("project.json"), "{}").expect("write");
            }
            let folders = ["own1", "own2"].map(|name| root.path().join(name));
            Self {
                steam: discover(&libraries),
                folders: folders.to_vec(),
                root,
            }
        }

        /// The found directory below the root, or why there is none.
        fn find(&self, name: Name<'_>) -> Result<String, Missing> {
            let places = Places {
                steam: &self.steam,
                folders: &self.folders,
                home: Some(self.root.path()),
            };
            places.find(name).map(|dir| {
                let root = self.root.path().canonicalize().expect("canonical");
                dir.canonicalize()
                    .expect("canonical")
                    .strip_prefix(root)
                    .expect("inside")
                    .to_str()
                    .expect("UTF-8")
                    .to_owned()
            })
        }
    }

    const FIRST: &str = "steam1/steamapps/workshop/content/431960";
    const SECOND: &str = "steam2/steamapps/workshop/content/431960";
    const MY: &str = "steam1/steamapps/common/wallpaper_engine/projects/myprojects";

    #[test]
    fn a_number_is_found_in_any_library_and_then_in_the_own_folders() {
        let machine = Machine::with(&[
            &format!("{SECOND}/11"),
            &format!("{FIRST}/22"),
            &format!("{SECOND}/22"),
            "own1/22",
            "own2/33",
            &format!("{MY}/33"),
            &format!("{MY}/34"),
        ]);
        let find = |number| machine.find(Name::Workshop(number));
        assert_eq!(find(11), Ok(format!("{SECOND}/11")));
        assert_eq!(find(22), Ok(format!("{FIRST}/22")));
        assert_eq!(find(33), Ok("own2/33".into()));
        assert_eq!(find(34), Ok(format!("{MY}/34")));
        let Err(Missing::NotFound(asked)) = find(44) else {
            panic!("44 is nowhere");
        };
        assert_eq!(
            asked.len(),
            6,
            "Workshop, own folders, myprojects: {asked:?}"
        );
    }

    #[test]
    fn an_own_folder_may_be_the_project_itself() {
        let mut machine = Machine::with(&["own/555", "own/aurora", "own/555/555"]);
        let own = machine.root.path().join("own");
        machine.folders = vec![own.join("aurora"), own.join("555")];
        assert_eq!(
            machine.find(Name::Folder("aurora")),
            Ok("own/aurora".into())
        );
        assert_eq!(
            machine.find(Name::Workshop(555)),
            Ok("own/555/555".into()),
            "what a folder holds comes first"
        );
        fs::remove_file(own.join("555/555/project.json")).expect("remove");
        assert_eq!(machine.find(Name::Workshop(555)), Ok("own/555".into()));
        assert!(machine.find(Name::Workshop(556)).is_err());
        fs::remove_file(own.join("555/project.json")).expect("remove");
        assert!(
            machine.find(Name::Workshop(555)).is_err(),
            "no project in it"
        );
    }

    #[test]
    fn a_failure_says_where_it_looked() {
        let nowhere = Places {
            steam: &SteamLibraries::default(),
            folders: &[],
            home: None,
        };
        let missing = nowhere
            .find(Name::Workshop(5))
            .expect_err("nowhere to look");
        assert_eq!(
            missing.to_string(),
            "there is no Steam library and no folder with wallpapers to look in"
        );
        let folders = [PathBuf::from("/a"), PathBuf::from("/b")];
        let missing = Places {
            folders: &folders,
            ..nowhere
        }
        .find(Name::Workshop(5));
        let shown = missing.expect_err("no such folders").to_string();
        assert_eq!(shown.replace('\\', "/"), "no wallpaper in /a/5, /b/5");
    }

    #[test]
    fn a_folder_name_is_found_in_the_first_own_folder_and_then_in_myprojects() {
        let machine = Machine::with(&[
            "own1/aurora",
            "own2/aurora",
            "own2/лес и река",
            &format!("{MY}/mine"),
            &format!("{MY}/aurora"),
            &format!("{FIRST}/55"),
        ]);
        let find = |name| machine.find(Name::Folder(name));
        assert_eq!(find("aurora"), Ok("own1/aurora".into()));
        assert_eq!(find("лес и река"), Ok("own2/лес и река".into()));
        assert_eq!(find("mine"), Ok(format!("{MY}/mine")));
        assert!(
            matches!(find("55"), Err(Missing::NotFound(_))),
            "not the Workshop"
        );
    }

    #[test]
    fn a_name_cannot_leave_its_folder() {
        let machine = Machine::with(&["own1/a/b", "outside"]);
        for name in ["", ".", "..", "../outside", "a/b", "a/", "/", "a\\b", "a\0"] {
            assert_eq!(
                machine.find(Name::Folder(name)),
                Err(Missing::BadName),
                "{name:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_wallpaper_is_called_so_that_its_name_leads_back() {
        let machine = Machine::with(&[
            &format!("{FIRST}/22"),
            &format!("{SECOND}/22"),
            &format!("{MY}/mine"),
            &format!("{MY}/aurora"),
            "own1/aurora",
            "own1/none",
            "own1/0",
            "own1/~",
            "own1/ ",
            "own2/33",
            "own2/22",
            "own2/007",
            "elsewhere/лес и река",
        ]);
        let outside = tempfile::tempdir().expect("temp dir");
        fs::write(outside.path().join("project.json"), "{}").expect("write");
        std::os::unix::fs::symlink(
            machine.root.path().join("own1/aurora"),
            machine.root.path().join("link"),
        )
        .expect("link");
        let places = Places {
            steam: &machine.steam,
            folders: &machine.folders,
            home: Some(machine.root.path()),
        };
        let my = format!("~/{MY}/aurora");
        for (directory, name) in [
            (&*format!("{FIRST}/22"), "22"),
            (&*format!("{SECOND}/22"), "22"),
            (&*format!("{MY}/mine"), "mine"),
            // The own folder comes first under this name.
            (&*format!("{MY}/aurora"), &*my),
            ("own1/aurora", "aurora"),
            ("own1/none", "~/own1/none"),
            ("own1/0", "~/own1/0"),
            ("own1/~", "~/own1/~"),
            ("own1/ ", "~/own1/ "),
            ("own2/33", "33"),
            ("own2/22", "~/own2/22"),
            ("own2/007", "007"),
            ("elsewhere/лес и река", "~/elsewhere/лес и река"),
            ("link", "~/link"),
        ] {
            let directory = machine.root.path().join(directory);
            assert_eq!(places.name_of(&directory).as_deref(), Some(name));
        }
        assert_eq!(
            places.name_of(outside.path()).as_deref(),
            outside.path().to_str()
        );
        assert_eq!(places.name_of(Path::new("own1/aurora/..")), None);
        assert_eq!(
            places.name_of(&machine.root.path().join("a\nb")),
            None,
            "a line break has no place in a name"
        );
    }

    #[test]
    fn a_path_is_absolute_or_from_home() {
        let machine = Machine::with(&["own1/aurora"]);
        assert_eq!(
            machine.find(Name::Path("~/own1/aurora")),
            Ok("own1/aurora".into())
        );
        let absolute = machine.root.path().join("own1/aurora");
        assert_eq!(
            machine.find(Name::Path(absolute.to_str().expect("UTF-8"))),
            Ok("own1/aurora".into())
        );
        for path in ["own1/aurora", "", "~", "~other/a"] {
            assert_eq!(
                machine.find(Name::Path(path)),
                Err(Missing::BadName),
                "{path:?}"
            );
        }
        let homeless = Places {
            steam: &machine.steam,
            folders: &[],
            home: None,
        };
        assert_eq!(
            homeless.find(Name::Path("~/own1/aurora")),
            Err(Missing::BadName)
        );
    }

    #[test]
    fn a_directory_without_a_project_is_passed_over() {
        let machine = Machine::with(&["own2/aurora"]);
        fs::create_dir_all(machine.root.path().join("own1/aurora")).expect("mkdir");
        fs::create_dir_all(machine.root.path().join("own1/dir/project.json")).expect("mkdir");
        assert_eq!(
            machine.find(Name::Folder("aurora")),
            Ok("own2/aurora".into())
        );
        assert!(
            machine.find(Name::Folder("dir")).is_err(),
            "project.json is a file"
        );
    }
}
