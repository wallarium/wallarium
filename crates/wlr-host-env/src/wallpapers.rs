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
    #[error("no wallpaper in {}", .0.iter().map(|dir| dir.display().to_string()).collect::<Vec<_>>().join(", "))]
    NotFound(Vec<PathBuf>),
}

impl Places<'_> {
    /// The directory of the wallpaper called `name`: the first of these that
    /// holds a `project.json`.
    /// - A number: `<library>/steamapps/workshop/content/431960/<number>` in
    ///   every Steam library, then `<folder>/<number>`.
    /// - A folder name: `<folder>/<name>`, then `myprojects/<name>` of every
    ///   Steam library.
    /// - A path: that directory.
    ///
    /// # Errors
    ///
    /// [`Missing`], with the places asked.
    pub fn find(&self, name: Name<'_>) -> Result<PathBuf, Missing> {
        let folders = self.folders.iter().map(PathBuf::as_path);
        let asked: Vec<PathBuf> = match name {
            Name::Workshop(number) => self
                .steam
                .dirs(SourceKind::Workshop)
                .chain(folders)
                .map(|dir| dir.join(number.to_string()))
                .collect(),
            Name::Folder(name) => {
                if !is_one_component(name) {
                    return Err(Missing::BadName);
                }
                folders
                    .chain(self.steam.dirs(SourceKind::MyProjects))
                    .map(|dir| dir.join(name))
                    .collect()
            }
            Name::Path(path) => vec![self.absolute(path).ok_or(Missing::BadName)?],
        };
        match asked.iter().find(|dir| dir.join("project.json").is_file()) {
            Some(found) => Ok(found.clone()),
            None => Err(Missing::NotFound(asked)),
        }
    }

    fn absolute(&self, path: &str) -> Option<PathBuf> {
        let path = match path.strip_prefix("~/") {
            Some(rest) => self.home?.join(rest),
            None => PathBuf::from(path),
        };
        path.is_absolute().then_some(path)
    }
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
        ]);
        let find = |number| machine.find(Name::Workshop(number));
        assert_eq!(find(11), Ok(format!("{SECOND}/11")));
        assert_eq!(find(22), Ok(format!("{FIRST}/22")));
        assert_eq!(find(33), Ok("own2/33".into()));
        let Err(Missing::NotFound(asked)) = find(44) else {
            panic!("44 is nowhere");
        };
        assert_eq!(asked.len(), 4, "both libraries and both folders: {asked:?}");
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
