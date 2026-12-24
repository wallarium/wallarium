//! Explicit local preset resolution with isolated anchored import authorities.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    ContentError, Limits, Project, PropertyRejection, PropertySnapshot, PropertyValue,
    RejectionCode, ValueSource, assets, invalid, project,
};

const MAX_PRESETS: usize = 8;

/// Opaque import authority, valid only in its owning resolved project's namespace.
#[derive(Debug, Clone)]
pub struct ImportOrigin {
    owner: Arc<()>,
    index: usize,
}

/// A classified base project with effective values and separate preset imports.
#[derive(Debug)]
pub struct ResolvedProject {
    project: Project,
    properties: PropertySnapshot,
    base_root: PathBuf,
    import_roots: Vec<File>,
    origins: Vec<ImportOrigin>,
    owner: Arc<()>,
    value_origins: BTreeMap<String, usize>,
    user_keys: BTreeSet<String>,
}

impl ResolvedProject {
    /// Lays user values over the default/preset layers and re-projects the
    /// effective project metadata. All values are validated first; on error
    /// nothing changes. Later calls add to (or replace) earlier user values.
    ///
    /// # Errors
    /// Unknown name, wrong type, out-of-range value, unknown combo option,
    /// unsupported property type, or the property snapshot budget.
    pub fn apply_user_values(
        &mut self,
        values: &BTreeMap<String, PropertyValue>,
    ) -> Result<(), PropertyRejection> {
        if values.is_empty() {
            return Ok(());
        }
        let properties = self.properties.with_user_values(values)?;
        let mut project = self.project.clone();
        properties
            .project_into(project.data_mut())
            .map_err(|error| {
                PropertyRejection::new(RejectionCode::OutOfRange, error.to_string())
            })?;
        self.properties = properties;
        self.project = project;
        self.user_keys.extend(values.keys().cloned());
        Ok(())
    }

    /// Which layer supplied the effective value of a user definition.
    /// None for a name the base project does not define.
    #[must_use]
    pub fn value_source(&self, name: &str) -> Option<ValueSource> {
        if !self.properties.definitions().contains_key(name) {
            None
        } else if self.user_keys.contains(name) {
            Some(ValueSource::User)
        } else if self.value_origins.contains_key(name) {
            Some(ValueSource::Preset)
        } else {
            Some(ValueSource::Default)
        }
    }

    /// Returns base metadata with only property values projected from presets.
    pub fn project(&self) -> &Project {
        &self.project
    }

    /// Returns original definitions, effective values and non-schema overrides.
    pub fn properties(&self) -> &PropertySnapshot {
        &self.properties
    }

    /// Returns the base root for existing project/package/shared asset loading.
    ///
    /// This path does not confer authority to open any preset import.
    pub fn base_root(&self) -> &Path {
        &self.base_root
    }

    /// Enumerates import authorities in selected-outermost to innermost order.
    pub fn import_origins(&self) -> &[ImportOrigin] {
        &self.origins
    }

    /// Returns the winning preset origin for an effective user-property override.
    ///
    /// None means the value came from the base/default. Some identifies the
    /// supplying preset even for null or non-file values; it is not a file claim.
    pub fn value_import_origin(&self, key: &str) -> Option<&ImportOrigin> {
        self.value_origins
            .get(key)
            .map(|index| &self.origins[*index])
    }

    /// Opens an explicitly addressed preset import without base/shared fallback.
    ///
    /// Only relative files beneath the authored `files/` import directory are
    /// accessible. Symlinks, traversal, missing files and oversized files fail.
    /// The returned file remains anchored even if the directory is renamed.
    ///
    /// # Errors
    /// Rejects foreign origins and unsafe, unavailable or over-budget imports.
    pub fn open_import(&self, origin: &ImportOrigin, relative: &str) -> Result<File, ContentError> {
        if !Arc::ptr_eq(&origin.owner, &self.owner) {
            return Err(invalid(
                "preset import",
                "origin belongs to another resolved project",
            ));
        }
        assets::validate_name(relative)?;
        if !relative.starts_with("files/") {
            return Err(invalid("preset import", "import must be beneath files/"));
        }
        let root = self
            .import_roots
            .get(origin.index)
            .ok_or_else(|| invalid("preset import", "unknown import origin"))?;
        assets::open_file(root, relative, Limits::default().asset_bytes)?
            .ok_or_else(|| invalid(relative, "preset import not found"))
    }
}

/// The project a preset says it changes, by its dependency identifier; `None`
/// for a project that is no preset. The identifier is as authored:
/// [`resolve_project`] checks it.
///
/// # Errors
/// The directory or its metadata cannot be read, or a preset names no project.
pub fn preset_dependency(root: &Path) -> Result<Option<String>, ContentError> {
    let data = project::read_project_data(&assets::open_root(root, "project directory")?)?;
    if data.get("preset").is_none() {
        return Ok(None);
    }
    data.get("dependency")
        .and_then(serde_json::Value::as_str)
        .map(|id| Some(id.to_owned()))
        .ok_or_else(|| invalid("project.json", "preset requires a dependency identifier"))
}

/// Resolves an explicitly selected preset over an explicitly selected project.
///
/// The preset's own dependency identifier is bound to `project_root` (the
/// caller named both directories, so nothing is searched); further hops use
/// `dependencies` exactly like [`resolve_project`].
///
/// # Errors
/// `preset_root` is not a preset project, its dependency identifier is already
/// bound to another root, or any [`resolve_project`] error.
pub fn resolve_project_with_preset(
    project_root: &Path,
    preset_root: &Path,
    dependencies: &BTreeMap<String, PathBuf>,
) -> Result<ResolvedProject, ContentError> {
    let root = assets::open_root(preset_root, "preset directory")?;
    let data = project::read_project_data(&root)?;
    if data.get("preset").is_none() {
        return Err(invalid(
            "preset project.json",
            "selected preset directory is not a preset project (no preset object)",
        ));
    }
    let id = data
        .get("dependency")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            invalid(
                "preset project.json",
                "preset requires a dependency identifier",
            )
        })?;
    let mut bound = dependencies.clone();
    if let Some(existing) = bound.get(id)
        && existing != project_root
    {
        return Err(invalid(
            "preset project.json",
            "preset dependency identifier is already bound to another root",
        ));
    }
    bound.insert(id.to_owned(), project_root.to_owned());
    resolve_project(preset_root, &bound)
}

/// Resolves an explicitly selected local project using only allowlisted dependencies.
///
/// Dependency identifiers are single bounded ASCII components, never paths.
/// Presets apply from the base outward; the selected preset wins. No root search,
/// download, subscription or fallback to preset code/material/shader files occurs.
/// Eight preset hops are allowed; cycles use the identity of opened directories.
///
/// # Errors
/// Reports malformed/bounded metadata, missing or unsafe dependencies, cycles,
/// unsupported base types (including Application) and invalid property budgets.
pub fn resolve_project(
    selected_root: &Path,
    dependencies: &BTreeMap<String, PathBuf>,
) -> Result<ResolvedProject, ContentError> {
    let mut next = selected_root.to_owned();
    let mut seen = BTreeSet::new();
    let mut presets = Vec::new();
    let mut import_roots = Vec::new();
    let owner = Arc::new(());
    loop {
        let root = assets::open_root(&next, "project directory")?;
        let identity = directory_identity(&root)?;
        if !seen.insert(identity) {
            return Err(invalid("project.json", "local preset dependency cycle"));
        }
        let mut data = project::read_project_data(&root)?;
        if let Some(preset) = data
            .as_object_mut()
            .and_then(|object| object.remove("preset"))
        {
            // Authored preset metadata can retain an empty entry placeholder.
            // A nonempty entry or any type still declares a conflicting project.
            if data.get("type").is_some()
                || data
                    .get("file")
                    .is_some_and(|file| file.as_str() != Some(""))
            {
                return Err(invalid(
                    "project.json",
                    "preset metadata requires absent type and absent or empty-string file",
                ));
            }
            if presets.len() >= MAX_PRESETS {
                return Err(invalid("project.json", "preset dependency depth exceeds 8"));
            }
            if !preset.is_object() {
                return Err(invalid(
                    "project.json",
                    "preset must be a property-value object",
                ));
            }
            let dependency = data
                .get("dependency")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    invalid("project.json", "preset requires a dependency identifier")
                })?;
            if dependency.is_empty()
                || dependency.len() > 128
                || !dependency
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(invalid(
                    "project.json",
                    "unsafe preset dependency identifier",
                ));
            }
            next = dependencies
                .get(dependency)
                .ok_or_else(|| {
                    invalid(
                        "project.json",
                        "dependency is not in the explicit local allowlist",
                    )
                })?
                .clone();
            presets.push(preset);
            import_roots.push(root);
        } else {
            let mut base = project::project_from_data(data)?;
            base.detect_unity_webgl(&root);
            let mut properties = base.property_snapshot()?;
            let mut value_origins = BTreeMap::new();
            for (index, preset) in presets.iter().enumerate().rev() {
                properties.apply(preset)?;
                if let Some(overrides) = preset.as_object() {
                    for key in overrides.keys() {
                        if properties.definitions().contains_key(key) {
                            value_origins.insert(key.clone(), index);
                        }
                    }
                }
            }
            properties.project_into(base.data_mut())?;
            let base_root = next.canonicalize().map_err(|source| ContentError::Io {
                asset: "project directory".into(),
                source,
            })?;
            let path_root = assets::open_root(&base_root, "project directory")?;
            if identity != directory_identity(&path_root)? {
                return Err(invalid(
                    "project directory",
                    "base root changed during resolution",
                ));
            }
            let origins = (0..import_roots.len())
                .map(|index| ImportOrigin {
                    owner: Arc::clone(&owner),
                    index,
                })
                .collect();
            return Ok(ResolvedProject {
                project: base,
                properties,
                base_root,
                import_roots,
                origins,
                owner,
                value_origins,
                user_keys: BTreeSet::new(),
            });
        }
    }
}

/// Directory identity for preset cycles and the base-root substitution check.
/// Security-relevant, so a directory without a readable identity fails closed.
fn directory_identity(
    root: &std::fs::File,
) -> Result<crate::fs_beneath::FileIdentity, ContentError> {
    crate::fs_beneath::FileIdentity::of(root).map_err(|source| ContentError::Io {
        asset: "project directory".into(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{
        io::Read,
        sync::atomic::{AtomicUsize, Ordering},
    };

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-preset-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn project(&self, name: &str, data: Value) -> PathBuf {
            let root = self.0.join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(
                root.join("project.json"),
                serde_json::to_vec(&data).unwrap(),
            )
            .unwrap();
            root
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn base() -> Value {
        json!({"type":"web","file":"index.html","general":{"properties":{
            "choice":{"type":"combo","value":1,"options":[{"value":1},{"value":"outer"}]},
            "label":{"text":"section"},
            "inner_only":{"value":null},
            "base_only":{"value":true}
        }}})
    }

    #[test]
    fn base_metadata_and_namespace_stay_separate_from_preset_imports() {
        let fixture = Fixture::new();
        let base_root = fixture.project("base", base());
        let inner = fixture.project(
            "inner",
            json!({"dependency":"base","preset":{"choice":2,"host":1,"inner_only":null}}),
        );
        let selected = fixture.project(
            "selected",
            json!({"dependency":"inner","preset":{"choice":"outer","host":2}}),
        );
        for (root, bytes) in [
            (&base_root, "base"),
            (&inner, "inner"),
            (&selected, "selected"),
        ] {
            std::fs::create_dir(root.join("files")).unwrap();
            std::fs::write(root.join("files/same.png"), bytes).unwrap();
            std::fs::write(root.join("index.html"), bytes).unwrap();
        }
        let shared = fixture.0.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("index.html"), b"shared").unwrap();
        std::fs::write(shared.join("only.txt"), b"shared only").unwrap();
        std::fs::write(selected.join("only.txt"), b"preset must not shadow shared").unwrap();
        let allowlist =
            BTreeMap::from([("base".into(), base_root.clone()), ("inner".into(), inner)]);
        let plain = resolve_project(&base_root, &BTreeMap::new()).unwrap();
        assert_eq!(plain.project(), &crate::load_project(&base_root).unwrap());
        assert!(plain.import_origins().is_empty());
        let resolved = resolve_project(&selected, &allowlist).unwrap();
        assert_eq!(resolved.base_root(), base_root.canonicalize().unwrap());
        assert_eq!(
            resolved.properties().definitions()["choice"].value(),
            Some(&json!("outer"))
        );
        assert_eq!(
            resolved.properties().definitions()["choice"].authored()["value"],
            1
        );
        assert_eq!(resolved.properties().external_overrides()["host"], 2);
        assert_eq!(resolved.project().properties()["choice"]["value"], "outer");
        assert_eq!(
            std::fs::read(resolved.base_root().join("index.html")).unwrap(),
            b"base"
        );
        let assets =
            crate::assets::Assets::open(resolved.base_root(), Some(&shared), Limits::default())
                .unwrap();
        assert_eq!(*assets.read("index.html").unwrap(), b"base");
        assert_eq!(*assets.read("only.txt").unwrap(), b"shared only");
        for (origin, expected) in resolved.import_origins().iter().zip(["selected", "inner"]) {
            let mut value = String::new();
            resolved
                .open_import(origin, "files/same.png")
                .unwrap()
                .read_to_string(&mut value)
                .unwrap();
            assert_eq!(value, expected);
            assert!(resolved.open_import(origin, "index.html").is_err());
            assert!(resolved.open_import(origin, "files/../index.html").is_err());
        }
        assert!(Arc::ptr_eq(
            &resolved.value_import_origin("choice").unwrap().owner,
            &resolved.import_origins()[0].owner,
        ));
        assert_eq!(resolved.value_import_origin("choice").unwrap().index, 0);
        assert_eq!(resolved.value_import_origin("inner_only").unwrap().index, 1);
        assert!(resolved.value_import_origin("base_only").is_none());
        assert!(resolved.value_import_origin("host").is_none());
        let other = resolve_project(&selected, &allowlist).unwrap();
        assert!(
            other
                .open_import(&resolved.import_origins()[0], "files/same.png")
                .is_err()
        );
        let forged = ImportOrigin {
            owner: Arc::clone(&resolved.owner),
            index: usize::MAX,
        };
        assert!(resolved.open_import(&forged, "files/same.png").is_err());
        std::os::unix::fs::symlink(
            base_root.join("files/same.png"),
            selected.join("files/link.png"),
        )
        .unwrap();
        assert!(
            resolved
                .open_import(&resolved.import_origins()[0], "files/link.png")
                .is_err()
        );
        let oversized = File::create(selected.join("files/large.png")).unwrap();
        oversized
            .set_len(Limits::default().asset_bytes as u64 + 1)
            .unwrap();
        assert!(
            resolved
                .open_import(&resolved.import_origins()[0], "files/large.png")
                .is_err()
        );
        assert!(
            resolved
                .open_import(&resolved.import_origins()[0], "files/missing.png")
                .is_err()
        );
        let moved = fixture.0.join("moved");
        std::fs::rename(&selected, &moved).unwrap();
        assert!(
            resolved
                .open_import(&resolved.import_origins()[0], "files/same.png")
                .is_ok(),
            "origin stays bound to opened directory"
        );
    }

    #[test]
    fn preset_empty_entry_placeholder_resolves_without_relaxing_executable_guard() {
        let fixture = Fixture::new();
        let base_root = fixture.project("base", base());
        let allowlist = BTreeMap::from([("base".into(), base_root)]);
        let selected = fixture.project(
            "selected",
            json!({
                "file":"", "dependency":"base", "preset":{"choice":null,"host":null}
            }),
        );
        let resolved = resolve_project(&selected, &allowlist).unwrap();
        assert_eq!(resolved.project().file(), "index.html");
        assert_eq!(
            resolved.properties().definitions()["choice"].value(),
            Some(&Value::Null)
        );
        assert_eq!(
            resolved.properties().definitions()["choice"].authored()["value"],
            1
        );
        assert_eq!(
            resolved.properties().external_overrides()["host"],
            Value::Null
        );
        for file in [
            json!("index.html"),
            Value::Null,
            json!(42),
            json!({}),
            json!([]),
        ] {
            fixture.project(
                "selected",
                json!({"file":file,"dependency":"base","preset":{}}),
            );
            assert!(
                resolve_project(&selected, &allowlist).is_err(),
                "conflicting/malformed entry must fail"
            );
        }
        for kind in [json!("application"), json!("web"), json!(""), Value::Null] {
            fixture.project(
                "selected",
                json!({"type":kind,"file":"","dependency":"base","preset":{}}),
            );
            assert!(
                resolve_project(&selected, &allowlist).is_err(),
                "preset must not declare a project type"
            );
        }
    }

    #[test]
    fn missing_unsafe_cycle_depth_application_and_invalid_envelope_fail() {
        let fixture = Fixture::new();
        let selected = fixture.project("selected", json!({"dependency":"missing","preset":{}}));
        assert!(resolve_project(&selected, &BTreeMap::new()).is_err());
        fixture.project("selected", json!({"dependency":"../escape","preset":{}}));
        assert!(resolve_project(&selected, &BTreeMap::new()).is_err());
        fixture.project("selected", json!({"dependency":"self","preset":{}}));
        assert!(
            resolve_project(
                &selected,
                &BTreeMap::from([("self".into(), selected.clone())])
            )
            .is_err()
        );
        let app = fixture.project("app", json!({"type":"application","file":"run.exe"}));
        fixture.project("selected", json!({"dependency":"app","preset":{}}));
        assert!(resolve_project(&selected, &BTreeMap::from([("app".into(), app)])).is_err());
        fixture.project("selected", json!({"dependency":"base","preset":[]}));
        assert!(resolve_project(&selected, &BTreeMap::new()).is_err());
        let mut allowlist = BTreeMap::new();
        for index in 0..9 {
            let root = fixture.project(
                &format!("depth{index}"),
                json!({"dependency":format!("depth{}", index+1),"preset":{}}),
            );
            allowlist.insert(format!("depth{index}"), root);
        }
        let base_root = fixture.project("base", base());
        allowlist.insert("depth9".into(), base_root);
        assert!(resolve_project(&allowlist["depth0"], &allowlist).is_err());
    }
}
