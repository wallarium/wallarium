//! `project.json` metadata of one wallpaper project, read as untrusted input.
//!
//! Only the fields the catalog shows are read: title, type, preview, file,
//! description, tags, content rating, Workshop id and preset dependency.
//! Every string is bounded and stripped of control characters; the preview
//! path must stay inside the project directory.

use std::{
    io::Read,
    path::{Component, Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Largest `project.json` the catalog reads (bytes). Real projects with big
/// property sets stay under 200 KiB.
pub const MAX_PROJECT_JSON_BYTES: u64 = 1 << 20;
/// Longest title kept, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// Longest description kept, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 4000;
/// Most tags kept per project.
pub const MAX_TAGS: usize = 16;
/// Longest tag kept, in characters.
pub const MAX_TAG_CHARS: usize = 48;

/// Wallpaper type as declared by the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectType {
    /// Scene (`type: scene`).
    Scene,
    /// Video (`type: video`).
    Video,
    /// Web page (`type: web`).
    Web,
    /// Application (recognized, never executed by the engine).
    Application,
    /// Preset project: no type of its own, changes a base project (`dependency`).
    Preset,
    /// Missing or unknown type.
    Unknown,
}

impl ProjectType {
    fn parse(value: Option<&str>, has_dependency: bool) -> Self {
        match value.map(str::to_ascii_lowercase).as_deref() {
            Some("scene") => Self::Scene,
            Some("video") => Self::Video,
            Some("web") => Self::Web,
            Some("application") => Self::Application,
            None | Some("preset") if has_dependency => Self::Preset,
            _ => Self::Unknown,
        }
    }
}

/// Content rating declared by the author.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContentRating {
    /// `Everyone`.
    Everyone,
    /// `Questionable`.
    Questionable,
    /// `Mature`.
    Mature,
    /// Not declared.
    Unrated,
}

impl ContentRating {
    fn parse(value: Option<&str>) -> Self {
        match value.map(str::to_ascii_lowercase).as_deref() {
            Some("everyone") => Self::Everyone,
            Some("questionable") => Self::Questionable,
            Some("mature") => Self::Mature,
            _ => Self::Unrated,
        }
    }
}

/// Catalog metadata of one project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectMeta {
    /// Title, or the directory name when the project has none.
    pub title: String,
    /// Declared type.
    pub kind: ProjectType,
    /// Preview image inside the project directory, if declared and present.
    pub preview: Option<PathBuf>,
    /// Entry file named by the project (`scene.json`, `video.mp4`, `index.html`).
    pub file: Option<String>,
    /// Author description (plain text, may contain newlines).
    pub description: String,
    /// Author tags.
    pub tags: Vec<String>,
    /// Content rating.
    pub rating: ContentRating,
    /// Workshop id declared in the project.
    pub workshop_id: Option<String>,
    /// Workshop id of the base project of a preset.
    pub dependency: Option<String>,
    /// Number of user properties the author declared.
    pub property_count: usize,
}

/// Why a project directory is not shown in the catalog.
#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    /// `project.json` is missing or unreadable.
    #[error("reading {path:?}")]
    Read {
        /// The file.
        path: PathBuf,
        /// The cause.
        #[source]
        source: std::io::Error,
    },
    /// `project.json` exceeds [`MAX_PROJECT_JSON_BYTES`].
    #[error("{path:?} is larger than {MAX_PROJECT_JSON_BYTES} bytes")]
    TooLarge {
        /// The file.
        path: PathBuf,
    },
    /// Not a JSON object.
    #[error("{path:?} is not a valid project.json")]
    Invalid {
        /// The file.
        path: PathBuf,
        /// The cause, if JSON parsing failed.
        #[source]
        source: Option<serde_json::Error>,
    },
}

/// Reads and parses `dir/project.json` with the size limit.
///
/// A FIFO, socket or device in place of the file is refused without blocking
/// ([`wlr_host_env::untrusted_file`]).
///
/// # Errors
///
/// [`ProjectError`] when the file is missing, not a regular file, too large or
/// not a project object.
pub fn read_project(dir: &Path) -> Result<ProjectMeta, ProjectError> {
    let path = dir.join("project.json");
    let read_error = |source| ProjectError::Read {
        path: path.clone(),
        source,
    };
    let file = wlr_host_env::untrusted_file::open_regular(&path).map_err(read_error)?;
    let mut bytes = Vec::new();
    file.take(MAX_PROJECT_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > MAX_PROJECT_JSON_BYTES {
        return Err(ProjectError::TooLarge { path });
    }
    parse_project(dir, &bytes).ok_or_else(|| ProjectError::Invalid {
        source: serde_json::from_slice::<Value>(strip_bom(&bytes)).err(),
        path,
    })
}

/// Parses `project.json` bytes of the project in `dir`; `None` if it is not a JSON object.
///
/// The preview is kept only when it names a relative path inside `dir` that
/// exists (symlinks leaving the directory are refused).
pub fn parse_project(dir: &Path, bytes: &[u8]) -> Option<ProjectMeta> {
    let value: Value = serde_json::from_slice(strip_bom(bytes)).ok()?;
    let object = value.as_object()?;
    let text = |key: &str| object.get(key).and_then(Value::as_str);

    let dependency = object
        .get("dependency")
        .and_then(scalar_string)
        .map(|id| clean_line(&id, 32))
        .filter(|id| !id.is_empty());
    let title = text("title")
        .map(|title| clean_line(title, MAX_TITLE_CHARS))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|name| clean_line(&name.to_string_lossy(), MAX_TITLE_CHARS))
                .unwrap_or_default()
        });
    let tags = object
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            let mut out: Vec<String> = Vec::new();
            for tag in tags.iter().filter_map(Value::as_str) {
                let tag = clean_line(tag, MAX_TAG_CHARS);
                if !tag.is_empty() && !out.contains(&tag) && out.len() < MAX_TAGS {
                    out.push(tag);
                }
            }
            out
        })
        .unwrap_or_default();
    let property_count = object
        .get("general")
        .and_then(|general| general.get("properties"))
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);

    Some(ProjectMeta {
        title,
        kind: ProjectType::parse(text("type"), dependency.is_some()),
        preview: text("preview").and_then(|preview| resolve_inside(dir, preview)),
        file: text("file")
            .map(|file| clean_line(file, 255))
            .filter(|file| !file.is_empty()),
        description: text("description")
            .map(clean_description)
            .unwrap_or_default(),
        tags,
        rating: ContentRating::parse(text("contentrating")),
        workshop_id: object
            .get("workshopid")
            .and_then(scalar_string)
            .map(|id| clean_line(&id, 32))
            .filter(|id| !id.is_empty()),
        dependency,
        property_count,
    })
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Workshop ids appear both as strings and as numbers.
fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// One line: control characters become spaces, runs of whitespace collapse, bounded length.
pub(crate) fn clean_line(text: &str, max_chars: usize) -> String {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    let joined = words.join(" ");
    if joined.chars().count() <= max_chars {
        return joined;
    }
    let mut out: String = joined.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Multi-line description: keeps newlines (at most two in a row), drops other controls.
fn clean_description(text: &str) -> String {
    let mut out = String::new();
    let mut newlines = 0;
    let mut count = 0;
    for c in text.chars() {
        if count >= MAX_DESCRIPTION_CHARS {
            out.push('…');
            break;
        }
        match c {
            '\n' => {
                newlines += 1;
                if newlines <= 2 {
                    out.push('\n');
                    count += 1;
                }
            }
            '\r' => {}
            c if c.is_control() => {}
            c => {
                newlines = 0;
                out.push(c);
                count += 1;
            }
        }
    }
    out.trim().to_owned()
}

/// `dir/relative` if `relative` is a plain relative path that exists and, after
/// resolving symlinks, stays inside `dir`.
pub(crate) fn resolve_inside(dir: &Path, relative: &str) -> Option<PathBuf> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || relative.as_os_str().len() > 1024
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let joined = dir.join(relative);
    let canonical = joined.canonicalize().ok()?;
    let root = dir.canonicalize().ok()?;
    (canonical.starts_with(&root) && canonical.is_file()).then_some(joined)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn reads_catalog_fields() {
        let dir = TempDir::new();
        std::fs::write(dir.path().join("preview.gif"), b"GIF89a").expect("write preview");
        let json = br#"{"title":"  Aurora\n Sky ","type":"Scene","preview":"preview.gif",
            "file":"scene.json","description":"line1\r\n\n\n\nline2","tags":["Nature","Nature","Sci-Fi"],
            "contentrating":"Questionable","workshopid":1234,
            "general":{"properties":{"a":{},"b":{}}}}"#;
        let meta = parse_project(dir.path(), json).expect("valid project");
        assert_eq!(meta.title, "Aurora Sky");
        assert_eq!(meta.kind, ProjectType::Scene);
        assert_eq!(meta.preview, Some(dir.path().join("preview.gif")));
        assert_eq!(meta.file.as_deref(), Some("scene.json"));
        assert_eq!(meta.description, "line1\n\nline2");
        assert_eq!(meta.tags, ["Nature", "Sci-Fi"]);
        assert_eq!(meta.rating, ContentRating::Questionable);
        assert_eq!(meta.workshop_id.as_deref(), Some("1234"));
        assert_eq!(meta.property_count, 2);
    }

    #[test]
    fn bom_and_missing_fields() {
        let dir = TempDir::new();
        let meta = parse_project(dir.path(), b"\xEF\xBB\xBF{}").expect("object");
        assert_eq!(meta.kind, ProjectType::Unknown);
        assert_eq!(meta.rating, ContentRating::Unrated);
        assert!(!meta.title.is_empty(), "falls back to the directory name");
        assert!(meta.preview.is_none());
        assert!(parse_project(dir.path(), b"[1,2]").is_none());
        assert!(parse_project(dir.path(), b"{not json").is_none());
    }

    #[test]
    fn preset_without_type() {
        let dir = TempDir::new();
        let meta = parse_project(
            dir.path(),
            br#"{"title":"Night","dependency":"987","preset":{}}"#,
        )
        .expect("object");
        assert_eq!(meta.kind, ProjectType::Preset);
        assert_eq!(meta.dependency.as_deref(), Some("987"));
    }

    #[test]
    fn preview_cannot_leave_the_project() {
        let root = TempDir::new();
        let project = root.path().join("p");
        std::fs::create_dir(&project).expect("mkdir");
        std::fs::write(root.path().join("secret.png"), b"x").expect("write");
        for bad in ["../secret.png", "/etc/passwd", "", "missing.png"] {
            assert_eq!(resolve_inside(&project, bad), None, "{bad:?}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path().join("secret.png"), project.join("link.png"))
                .expect("symlink");
            assert_eq!(resolve_inside(&project, "link.png"), None);
        }
    }

    #[test]
    fn long_strings_are_bounded() {
        let dir = TempDir::new();
        let title = "x".repeat(10_000);
        let tags: Vec<String> = (0..100).map(|i| format!("t{i}")).collect();
        let json =
            serde_json::json!({"title": title, "tags": tags, "description": "y".repeat(100_000)});
        let meta = parse_project(dir.path(), json.to_string().as_bytes()).expect("object");
        assert_eq!(meta.title.chars().count(), MAX_TITLE_CHARS + 1);
        assert_eq!(meta.tags.len(), MAX_TAGS);
        assert!(meta.description.chars().count() <= MAX_DESCRIPTION_CHARS + 1);
    }

    #[test]
    fn oversized_file_is_refused() {
        let dir = TempDir::new();
        let big = vec![b' '; usize::try_from(MAX_PROJECT_JSON_BYTES).expect("fits") + 10];
        std::fs::write(dir.path().join("project.json"), big).expect("write");
        assert!(matches!(
            read_project(dir.path()),
            Err(ProjectError::TooLarge { .. })
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_project_json_is_refused_without_blocking() {
        let dir = TempDir::new();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.path().join("project.json"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .expect("mkfifo");
        let result = read_project(dir.path()).map(drop);
        assert!(matches!(result, Err(ProjectError::Read { .. })));
    }

    #[test]
    fn clean_line_collapses_and_bounds() {
        assert_eq!(clean_line("a\t\u{7}b\n\n c", 100), "a b c");
        assert_eq!(clean_line("abcdef", 3), "abc…");
        assert_eq!(clean_line("ab cd", 4), "ab c…");
        assert_eq!(clean_line("   ", 4), "");
    }
}
