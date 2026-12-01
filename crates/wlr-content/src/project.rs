use std::path::Path;

use crate::{ContentError, Limits, assets, invalid, unsupported};

/// Supported project dispatch types; classification does not start a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProjectKind {
    /// Authored image/effect/particle scene.
    Scene,
    /// Video file requiring a decoder.
    Video,
    /// Web page requiring an isolated browser.
    Web,
}

/// Validated project dispatch metadata, read before package or shared assets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    /// Backend selected by the explicit project type.
    kind: ProjectKind,
    /// Bounded project-relative entry path.
    file: String,
    data: serde_json::Value,
    /// Unity WebGL evidence of a Web project, found before any page runs.
    unity_webgl: Option<crate::unity::UnityEvidence>,
}

impl Project {
    /// Returns the type from the retained metadata snapshot.
    pub fn kind(&self) -> ProjectKind {
        self.kind
    }
    /// Returns the validated entry path from the retained metadata snapshot.
    pub fn file(&self) -> &str {
        &self.file
    }
    /// Returns the authored `title` from the retained metadata, if it is a string.
    pub fn title(&self) -> Option<&str> {
        self.data.get("title").and_then(serde_json::Value::as_str)
    }
    /// Builds bounded definitions and values from this project's retained metadata.
    ///
    /// On a projected Project these definitions already contain effective values.
    /// Use ResolvedProject::properties to retain original authored defaults.
    ///
    /// # Errors
    /// Reports invalid property structure or exceeded snapshot budgets.
    pub fn property_snapshot(&self) -> Result<crate::PropertySnapshot, ContentError> {
        crate::PropertySnapshot::from_project_data(&self.data)
    }

    /// Why this Web project was recognised as a Unity WebGL build, if it was.
    ///
    /// Unity WebGL is an ordinary Web project (decision `web/unity-webgl-supported`);
    /// the evidence only lets the launcher warn about load time and memory.
    pub fn unity_webgl(&self) -> Option<&'static str> {
        self.unity_webgl.map(crate::unity::UnityEvidence::describe)
    }

    /// Records Unity WebGL evidence of a Web project, before any page runs.
    ///
    /// Detection never refuses: a Unity WebGL build is an ordinary Web project
    /// (decision `web/unity-webgl-supported`, which revises `product/unity-unsupported`).
    pub(crate) fn detect_unity_webgl(&mut self, root: &std::fs::File) {
        self.unity_webgl = if self.kind == ProjectKind::Web {
            crate::unity::detect(root, &self.file)
        } else {
            None
        };
    }

    pub(crate) fn data_mut(&mut self) -> &mut serde_json::Value {
        &mut self.data
    }

    /// `general.supportsaudioprocessing`: the author declares that the
    /// wallpaper reacts to sound. Only a hint for Scene (often missing or
    /// stale there); the only static signal of a Web page besides its code.
    pub fn supports_audio_processing(&self) -> bool {
        self.data["general"]["supportsaudioprocessing"]
            .as_bool()
            .unwrap_or(false)
    }

    pub(crate) fn properties(&self) -> &serde_json::Value {
        &self.data["general"]["properties"]
    }
}

/// Reads only bounded loose `project.json` and classifies its explicit type.
///
/// Application projects are rejected before reading any entry, package or preview.
/// Unity WebGL Web projects are recognised from directory names and the entry
/// page and load as ordinary Web projects (decision `web/unity-webgl-supported`).
/// No backend or executable is launched by this function.
///
/// # Errors
/// Reports malformed/missing metadata, unsupported types and unsafe entry paths.
pub fn load_project(root: &Path) -> Result<Project, ContentError> {
    let root = assets::open_root(root, "project directory")?;
    let mut project = project_from_data(read_project_data(&root)?)?;
    project.detect_unity_webgl(&root);
    Ok(project)
}

pub(crate) fn read_project_data(root: &std::fs::File) -> Result<serde_json::Value, ContentError> {
    let bytes = assets::read_file(root, "project.json", Limits::default().json_bytes)?
        .ok_or_else(|| invalid("project.json", "missing project metadata"))?;
    // The same bounded metadata parser serves direct projects and local presets.
    serde_json::from_slice(&bytes).map_err(|e| invalid("project.json", format!("JSON: {e}")))
}

pub(crate) fn project_from_data(data: serde_json::Value) -> Result<Project, ContentError> {
    let kind = data
        .get("type")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("project.json", "type must be an explicit string"))?;
    if kind.len() > 64 {
        return Err(invalid("project.json", "type exceeds 64 bytes"));
    }
    let kind = if kind.eq_ignore_ascii_case("scene") {
        ProjectKind::Scene
    } else if kind.eq_ignore_ascii_case("video") {
        ProjectKind::Video
    } else if kind.eq_ignore_ascii_case("web") {
        ProjectKind::Web
    } else if kind.eq_ignore_ascii_case("application") {
        return Err(unsupported(
            "project.json",
            "application wallpapers execute external programs; execution and embedding are not supported",
        ));
    } else {
        return Err(unsupported(
            "project.json",
            format!("wallpaper type {kind:?}"),
        ));
    };
    let file = data
        .get("file")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("project.json", "file must be a relative entry path"))?;
    assets::validate_name(file)?;
    Ok(Project {
        kind,
        file: file.to_owned(),
        data,
        unity_webgl: None,
    })
}

/// Opens a regular project-relative media file through the anchored asset boundary.
///
/// The returned owned handle is passed directly to the decoder; it must not reopen
/// an unchecked pathname. Files over 8 GiB and symlinks/FIFOs are rejected.
///
/// # Errors
/// Reports unsafe paths, unavailable files and unsupported secure filesystem access.
pub fn open_project_file(root: &Path, entry: &str) -> Result<std::fs::File, ContentError> {
    let root = assets::open_root(root, "project directory")?;
    assets::open_file(&root, entry, 8 * 1024 * 1024 * 1024)?
        .ok_or_else(|| invalid(entry, "project file not found"))
}
