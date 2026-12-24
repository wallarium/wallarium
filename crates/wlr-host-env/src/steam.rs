//! Locating Wallpaper Engine content in Steam libraries.
//!
//! Steam lists its libraries in `steamapps/libraryfolders.vdf` (Valve KeyValues
//! text). Workshop items of Wallpaper Engine (app 431960) live in
//! `<library>/steamapps/workshop/content/431960/<id>/`, the user's own projects
//! in `<library>/steamapps/common/wallpaper_engine/projects/myprojects/<name>/`
//! and the shared engine assets in `<library>/steamapps/common/wallpaper_engine/assets`.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use crate::user_dirs::Os;

/// Steam app id of Wallpaper Engine.
pub const WALLPAPER_ENGINE_APP_ID: &str = "431960";
/// Largest `libraryfolders.vdf` read (bytes).
const MAX_VDF_BYTES: u64 = 1 << 20;
/// Deepest KeyValues nesting accepted.
const MAX_VDF_DEPTH: usize = 16;

/// Where a catalog source came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceKind {
    /// Steam Workshop subscriptions.
    Workshop,
    /// Wallpaper Engine's own projects (`myprojects`).
    MyProjects,
    /// A folder the user added.
    UserFolder,
}

/// A directory scanned for wallpaper projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// What it is.
    pub kind: SourceKind,
    /// The directory: either holds project subdirectories or is a project itself.
    pub path: PathBuf,
}

/// Steam installations found on this machine and what they contain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SteamLibraries {
    /// Library roots (each has a `steamapps` directory), canonical and unique.
    pub libraries: Vec<PathBuf>,
    /// Workshop and `myprojects` sources inside them.
    pub sources: Vec<Source>,
    /// Shared Wallpaper Engine assets directory, if installed.
    pub assets: Option<PathBuf>,
    /// Wallpaper Engine installations (`steamapps/common/wallpaper_engine`).
    pub engine_dirs: Vec<PathBuf>,
}

impl SteamLibraries {
    /// Some Steam library exists.
    pub fn steam_found(&self) -> bool {
        !self.libraries.is_empty()
    }

    /// Wallpaper Engine is installed in some library.
    pub fn engine_found(&self) -> bool {
        !self.engine_dirs.is_empty()
    }

    /// Directories of `kind`, in the order of the libraries.
    pub fn dirs(&self, kind: SourceKind) -> impl Iterator<Item = &Path> {
        self.sources
            .iter()
            .filter(move |source| source.kind == kind)
            .map(|source| source.path.as_path())
    }

    /// Workshop directories of Wallpaper Engine (they exist once something
    /// was ever subscribed).
    pub fn workshop_dirs(&self) -> impl Iterator<Item = &Path> {
        self.dirs(SourceKind::Workshop)
    }
}

/// Candidate Steam installation roots for this platform under the user's home.
pub fn steam_roots(home: &Path) -> Vec<PathBuf> {
    steam_roots_for(Os::CURRENT, Some(home), &|name| std::env::var_os(name))
}

/// Candidate Steam installation roots under the conventions of `os`, with the
/// environment read through `var`: a pure function, so every platform is
/// tested on any host (like [`crate::user_dirs::base_dir`]).
///
/// - Linux and other Unix: native Steam (`~/.local/share/Steam`, the
///   `~/.steam/steam` and `~/.steam/root` links, `$XDG_DATA_HOME/Steam`),
///   Flatpak (`~/.var/app/com.valvesoftware.Steam/.local/share/Steam` and
///   `…/data/Steam`) and Snap (`~/snap/steam/common/.local/share/Steam`).
/// - macOS: `~/Library/Application Support/Steam`.
/// - Windows: `%ProgramFiles(x86)%\Steam`, `%ProgramFiles%\Steam`, else
///   `C:\Program Files (x86)\Steam` (the registry is not read).
///
/// Duplicates (links to one directory) are merged later by [`discover`].
pub fn steam_roots_for(
    os: Os,
    home: Option<&Path>,
    var: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match os {
        Os::Xdg => {
            if let Some(home) = home {
                for rest in [
                    ".local/share/Steam",
                    ".steam/steam",
                    ".steam/root",
                    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
                    ".var/app/com.valvesoftware.Steam/data/Steam",
                    "snap/steam/common/.local/share/Steam",
                ] {
                    roots.push(home.join(rest));
                }
            }
            if let Some(data) = var("XDG_DATA_HOME")
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
            {
                let steam = data.join("Steam");
                if !roots.contains(&steam) {
                    roots.push(steam);
                }
            }
        }
        Os::MacOs => {
            if let Some(home) = home {
                roots.push(home.join("Library/Application Support/Steam"));
            }
        }
        Os::Windows => {
            for name in ["ProgramFiles(x86)", "ProgramFiles"] {
                if let Some(dir) = var(name).filter(|dir| !dir.is_empty()) {
                    let mut root = dir;
                    root.push("\\Steam");
                    roots.push(PathBuf::from(root));
                }
            }
            if roots.is_empty() {
                roots.push(PathBuf::from("C:\\Program Files (x86)\\Steam"));
            }
        }
    }
    roots
}

/// Finds Steam libraries from `roots` and the Wallpaper Engine content in them.
///
/// Each existing root is a library itself and lists the others in
/// `steamapps/libraryfolders.vdf` or `config/libraryfolders.vdf`. Missing
/// roots and listed paths are skipped, and an unreadable or
/// broken file gives the paths read before the error, and duplicates
/// (symlinked roots, the same library listed twice) are merged by canonical path.
pub fn discover(roots: &[PathBuf]) -> SteamLibraries {
    let mut libraries: Vec<PathBuf> = Vec::new();
    let add = |path: &Path, libraries: &mut Vec<PathBuf>| {
        if let Ok(canonical) = path.canonicalize()
            && canonical.join("steamapps").is_dir()
            && !libraries.contains(&canonical)
        {
            libraries.push(canonical);
        }
    };
    for root in roots {
        add(root, &mut libraries);
        for vdf in ["steamapps/libraryfolders.vdf", "config/libraryfolders.vdf"] {
            if let Some(text) = read_bounded(&root.join(vdf)) {
                for path in parse_library_folders(&text) {
                    add(&path, &mut libraries);
                }
            }
        }
    }

    let mut found = SteamLibraries::default();
    for library in &libraries {
        let steamapps = library.join("steamapps");
        let workshop = steamapps
            .join("workshop/content")
            .join(WALLPAPER_ENGINE_APP_ID);
        if workshop.is_dir() {
            found.sources.push(Source {
                kind: SourceKind::Workshop,
                path: workshop,
            });
        }
        let engine = steamapps.join("common/wallpaper_engine");
        if !engine.is_dir() {
            continue;
        }
        let my_projects = engine.join("projects/myprojects");
        if my_projects.is_dir() {
            found.sources.push(Source {
                kind: SourceKind::MyProjects,
                path: my_projects,
            });
        }
        let assets = engine.join("assets");
        if found.assets.is_none() && assets.is_dir() {
            found.assets = Some(assets);
        }
        found.engine_dirs.push(engine);
    }
    found.libraries = libraries;
    found
}

/// Whether `dir` looks like the shared Wallpaper Engine assets: a directory
/// with at least one of the folders scenes take from it.
pub fn looks_like_assets(dir: &Path) -> bool {
    ["materials", "shaders", "effects", "models"]
        .iter()
        .any(|sub| dir.join(sub).is_dir())
}

/// The assets directory a user typed: the `assets` folder itself or the
/// Wallpaper Engine installation that holds it; `None` when neither looks
/// like assets.
pub fn assets_from_input(path: &Path) -> Option<PathBuf> {
    [path.to_path_buf(), path.join("assets")]
        .into_iter()
        .find(|dir| looks_like_assets(dir))
}

fn read_bounded(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_VDF_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

/// Library paths listed in a `libraryfolders.vdf` text.
///
/// A library entry contains a `path` field (`"0" { "path" "/x" … }`).
/// Malformed input yields the paths read before the error.
pub fn parse_library_folders(text: &str) -> Vec<PathBuf> {
    let tokens = tokenize(text);
    let mut paths = Vec::new();
    let mut depth = 0_usize;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            Token::Open => depth += 1,
            Token::Close => depth = depth.saturating_sub(1),
            Token::Text(key) => {
                if depth > MAX_VDF_DEPTH {
                    break;
                }
                if let Some(Token::Text(value)) = tokens.get(i + 1) {
                    if depth == 2 && key.eq_ignore_ascii_case("path") {
                        paths.push(PathBuf::from(value));
                    }
                    i += 1;
                }
            }
        }
        i += 1;
    }
    paths
}

#[derive(Debug, PartialEq)]
enum Token {
    Text(String),
    Open,
    Close,
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => tokens.push(Token::Open),
            '}' => tokens.push(Token::Close),
            '"' => {
                let mut value = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some('n') => value.push('\n'),
                            Some('t') => value.push('\t'),
                            Some(other) => value.push(other),
                            None => break,
                        },
                        other => value.push(other),
                    }
                }
                tokens.push(Token::Text(value));
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            c if c.is_whitespace() => {}
            other => {
                let mut value = String::from(other);
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() || c == '{' || c == '}' || c == '"' {
                        break;
                    }
                    value.push(c);
                    chars.next();
                }
                tokens.push(Token::Text(value));
            }
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_current_format() {
        let text = r#""libraryfolders"
{
	"0"
	{
		"path"		"/home/u/.local/share/Steam"
		"label"		""
		"apps" { "431960" "826555680" }
	}
	// a comment
	"1" { "path" "/mnt/games/Steam\\Lib" "label" "big" }
}"#;
        assert_eq!(
            parse_library_folders(text),
            [
                PathBuf::from("/home/u/.local/share/Steam"),
                PathBuf::from("/mnt/games/Steam\\Lib")
            ]
        );
    }

    #[test]
    fn ignores_flat_library_entries_and_handles_malformed_input() {
        let text = r#""LibraryFolders" { "TimeNextStatsReport" "123" "ContentStatsID" "x" "1" "/data/steam" }"#;
        assert!(parse_library_folders(text).is_empty());
        assert!(parse_library_folders("{{{{\"path").is_empty());
        assert!(parse_library_folders("").is_empty());
    }

    #[test]
    fn discovers_workshop_myprojects_and_assets() {
        let home = tempfile::tempdir().expect("temp dir");
        let main = home.path().join("Steam");
        let second = home.path().join("Lib2");
        std::fs::create_dir_all(main.join("steamapps/common/wallpaper_engine/assets"))
            .expect("mkdir");
        std::fs::create_dir_all(main.join("steamapps/common/wallpaper_engine/projects/myprojects"))
            .expect("mkdir");
        std::fs::create_dir_all(second.join("steamapps/workshop/content/431960")).expect("mkdir");
        std::fs::write(
            main.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} \"1\" {{ \"path\" \"{}\" }} \"2\" {{ \"path\" \"/nonexistent\" }} }}",
                main.display(),
                second.display()
            ),
        )
        .expect("write vdf");
        let found = discover(&[main.clone(), home.path().join("missing")]);
        assert_eq!(found.libraries.len(), 2, "{found:?}");
        let kinds: Vec<SourceKind> = found.sources.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [SourceKind::MyProjects, SourceKind::Workshop]);
        assert!(found.assets.is_some());
    }

    fn mkdir(path: &Path) {
        std::fs::create_dir_all(path).expect("mkdir");
    }

    /// A Steam root with Wallpaper Engine (assets) and Workshop content.
    fn steam_with_engine(root: &Path) {
        mkdir(&root.join("steamapps/common/wallpaper_engine/assets/materials"));
        mkdir(&root.join("steamapps/workshop/content/431960/111"));
    }

    fn roots_under(home: &Path) -> Vec<PathBuf> {
        steam_roots_for(Os::Xdg, Some(home), &|_| None)
    }

    #[test]
    fn roots_cover_native_flatpak_and_snap_on_linux_and_the_defaults_elsewhere() {
        let home = Path::new("/home/u");
        let linux = steam_roots_for(Os::Xdg, Some(home), &|name| {
            (name == "XDG_DATA_HOME").then(|| OsString::from("/data/u"))
        });
        let shown: Vec<String> = linux.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(
            shown,
            [
                "/home/u/.local/share/Steam",
                "/home/u/.steam/steam",
                "/home/u/.steam/root",
                "/home/u/.var/app/com.valvesoftware.Steam/.local/share/Steam",
                "/home/u/.var/app/com.valvesoftware.Steam/data/Steam",
                "/home/u/snap/steam/common/.local/share/Steam",
                "/data/u/Steam",
            ]
        );
        // The default XDG_DATA_HOME is not listed twice; a relative one is ignored.
        let plain = steam_roots_for(Os::Xdg, Some(home), &|name| {
            (name == "XDG_DATA_HOME").then(|| OsString::from("rel"))
        });
        assert_eq!(plain.len(), 6);
        assert_eq!(
            steam_roots_for(Os::MacOs, Some(Path::new("/Users/u")), &|_| None),
            [PathBuf::from("/Users/u/Library/Application Support/Steam")]
        );
        let windows = steam_roots_for(Os::Windows, None, &|name| match name {
            "ProgramFiles(x86)" => Some(OsString::from(r"D:\Apps86")),
            "ProgramFiles" => Some(OsString::from(r"D:\Apps")),
            _ => None,
        });
        assert_eq!(
            windows,
            [
                PathBuf::from(r"D:\Apps86\Steam"),
                PathBuf::from(r"D:\Apps\Steam")
            ]
        );
        assert_eq!(
            steam_roots_for(Os::Windows, None, &|_| None),
            [PathBuf::from(r"C:\Program Files (x86)\Steam")]
        );
        assert!(steam_roots_for(Os::Xdg, None, &|_| None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn native_steam_through_its_links_is_one_library() {
        let home = tempfile::tempdir().expect("temp dir");
        let main = home.path().join(".local/share/Steam");
        steam_with_engine(&main);
        mkdir(&home.path().join(".steam"));
        std::os::unix::fs::symlink(&main, home.path().join(".steam/steam")).expect("link");
        std::os::unix::fs::symlink(&main, home.path().join(".steam/root")).expect("link");
        // The library also lists itself, by a path through a link.
        std::fs::write(
            main.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"0\" {{ \"path\" \"{}\" }} }}",
                home.path().join(".steam/steam").display()
            ),
        )
        .expect("write vdf");
        let found = discover(&roots_under(home.path()));
        assert_eq!(found.libraries.len(), 1, "{found:?}");
        assert!(found.steam_found() && found.engine_found());
        assert_eq!(found.workshop_dirs().count(), 1);
        assert_eq!(
            found.assets.as_deref(),
            Some(
                main.canonicalize()
                    .expect("canonical")
                    .join("steamapps/common/wallpaper_engine/assets")
                    .as_path()
            )
        );
    }

    #[test]
    fn flatpak_and_snap_steam_are_found() {
        for rest in [
            ".var/app/com.valvesoftware.Steam/.local/share/Steam",
            ".var/app/com.valvesoftware.Steam/data/Steam",
            "snap/steam/common/.local/share/Steam",
        ] {
            let home = tempfile::tempdir().expect("temp dir");
            steam_with_engine(&home.path().join(rest));
            let found = discover(&roots_under(home.path()));
            assert_eq!(found.libraries.len(), 1, "{rest}: {found:?}");
            assert!(found.engine_found(), "{rest}");
            assert!(found.assets.is_some(), "{rest}");
        }
    }

    #[test]
    fn a_broken_vdf_keeps_the_root_and_a_second_library_holds_the_engine() {
        let home = tempfile::tempdir().expect("temp dir");
        let main = home.path().join(".local/share/Steam");
        mkdir(&main.join("steamapps/workshop/content/431960"));
        std::fs::write(
            main.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\" { \"0\" { \"path\" \u{0} {{{{",
        )
        .expect("write broken vdf");
        let broken = discover(&roots_under(home.path()));
        assert_eq!(broken.libraries.len(), 1, "the root itself survives");
        assert!(!broken.engine_found());
        assert_eq!(broken.assets, None);

        // The list in config/ points to the drive with the engine.
        let games = home.path().join("games");
        mkdir(&games.join("steamapps/common/wallpaper_engine/assets/shaders"));
        mkdir(&main.join("config"));
        std::fs::write(
            main.join("config/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\" {{ \"1\" {{ \"path\" \"{}\" }} }}",
                games.display()
            ),
        )
        .expect("write vdf");
        let found = discover(&roots_under(home.path()));
        assert_eq!(found.libraries.len(), 2);
        assert!(found.engine_found());
        assert_eq!(found.workshop_dirs().count(), 1);
        assert!(found.assets.is_some());
    }

    #[test]
    fn steam_without_wallpaper_engine_and_no_steam_at_all() {
        let home = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            discover(&roots_under(home.path())),
            SteamLibraries::default()
        );
        mkdir(
            &home
                .path()
                .join(".local/share/Steam/steamapps/common/Portal"),
        );
        let found = discover(&roots_under(home.path()));
        assert!(found.steam_found());
        assert!(!found.engine_found());
        assert!(found.sources.is_empty());
    }

    #[test]
    fn assets_are_recognised_from_the_folder_or_the_installation() {
        let dir = tempfile::tempdir().expect("temp dir");
        let engine = dir.path().join("wallpaper_engine");
        mkdir(&engine.join("assets/materials"));
        assert_eq!(assets_from_input(&engine), Some(engine.join("assets")));
        assert_eq!(
            assets_from_input(&engine.join("assets")),
            Some(engine.join("assets"))
        );
        assert_eq!(assets_from_input(dir.path()), None);
        assert!(!looks_like_assets(&dir.path().join("missing")));
    }
}
