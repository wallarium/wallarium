//! Host substitutes for Wallpaper Engine `systemfont_<name>` text fonts.
//!
//! Wallpaper Engine names an operating-system font instead of shipping one.
//! The loader maps a known name to an ordered list of font files: the original
//! Windows file, then metric-compatible free substitutes, then visually similar
//! ones. Files are searched by name only under the system font directories the
//! host configured ([`set_system_font_roots`]), in sorted order, so the choice depends on the installed files alone (not on
//! fontconfig preferences). Every selection is reported as a content warning.
//! An unknown name or a name without any installed candidate is Unsupported.

use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::{ContentError, unsupported};

/// System font roots chosen by the host; content knows no OS font directories.
static HOST_ROOTS: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// Sets the system font directories searched for `systemfont_<name>` fonts.
///
/// The host calls this once, at process start, before any scene loads; the
/// list is fixed for the process. Without it no system font is found and a
/// `systemfont_` text font is Unsupported (an explicit font alias still works).
///
/// # Errors
/// Returns the rejected roots when the directories were already set.
pub fn set_system_font_roots(roots: Vec<PathBuf>) -> Result<(), Vec<PathBuf>> {
    HOST_ROOTS.set(roots)
}
/// Directory nesting below a root (Debian uses `truetype/<package>/`).
const MAX_DEPTH: usize = 8;
/// Directory entries visited across all roots before the scan stops.
const MAX_ENTRIES: usize = 100_000;
/// Same cap as an embedded project font.
const FONT_FILE_BYTES: u64 = crate::text::FONT_BYTES as u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Match {
    /// The font the wallpaper author saw.
    Original,
    /// Same advance widths and vertical metrics, different outlines.
    MetricCompatible,
    /// Same style class; layout width may differ.
    Similar,
}

impl Match {
    fn describe(self) -> &'static str {
        match self {
            Self::Original => "original font",
            Self::MetricCompatible => "metric-compatible substitute",
            Self::Similar => "similar substitute, metrics differ",
        }
    }
}

struct Family {
    name: &'static str,
    kind: Match,
    /// Lowercase file names; only static TrueType files are useful.
    files: &'static [&'static str],
}

const fn family(name: &'static str, kind: Match, files: &'static [&'static str]) -> Family {
    Family { name, kind, files }
}

const DEJAVU_SANS: Family = family("DejaVu Sans", Match::Similar, &["dejavusans.ttf"]);
const NOTO_SANS: Family = family("Noto Sans", Match::Similar, &["notosans-regular.ttf"]);
const LIBERATION_SANS_SIMILAR: Family = family(
    "Liberation Sans",
    Match::Similar,
    &["liberationsans-regular.ttf"],
);
const DEJAVU_SERIF: Family = family("DejaVu Serif", Match::Similar, &["dejavuserif.ttf"]);
const NOTO_SERIF: Family = family("Noto Serif", Match::Similar, &["notoserif-regular.ttf"]);
const LIBERATION_SERIF_SIMILAR: Family = family(
    "Liberation Serif",
    Match::Similar,
    &["liberationserif-regular.ttf"],
);
const DEJAVU_MONO: Family = family("DejaVu Sans Mono", Match::Similar, &["dejavusansmono.ttf"]);
const LIBERATION_MONO_SIMILAR: Family = family(
    "Liberation Mono",
    Match::Similar,
    &["liberationmono-regular.ttf"],
);
const NOTO_MONO: Family = family(
    "Noto Sans Mono",
    Match::Similar,
    &["notosansmono-regular.ttf"],
);
// Last resorts that macOS ships in /System/Library/Fonts/Supplemental, where
// none of the free families above is installed.
const ARIAL_SIMILAR: Family = family("Arial", Match::Similar, &["arial.ttf"]);
const GEORGIA_SIMILAR: Family = family("Georgia", Match::Similar, &["georgia.ttf"]);
const COURIER_NEW_SIMILAR: Family = family(
    "Courier New",
    Match::Similar,
    &["cour.ttf", "courier new.ttf"],
);

struct SystemFont {
    /// Normalized names: lowercase ASCII letters and digits only.
    names: &'static [&'static str],
    candidates: &'static [Family],
}

/// Known Windows font names. The corpus uses arial, segoe, consolas and cambria.
/// File names are those of Windows and of the free families on Linux; macOS
/// names the same Monotype/Microsoft fonts by their full name
/// (`Times New Roman.ttf`, `Courier New.ttf`, `Trebuchet MS.ttf`), so those
/// are listed too (decision `platform/system-font-roots-macos`).
const TABLE: &[SystemFont] = &[
    SystemFont {
        names: &["arial", "helvetica"],
        candidates: &[
            family("Arial", Match::Original, &["arial.ttf"]),
            family(
                "Liberation Sans",
                Match::MetricCompatible,
                &["liberationsans-regular.ttf"],
            ),
            family("Arimo", Match::MetricCompatible, &["arimo-regular.ttf"]),
            DEJAVU_SANS,
            NOTO_SANS,
        ],
    },
    SystemFont {
        names: &["segoe", "segoeui"],
        candidates: &[
            family("Segoe UI", Match::Original, &["segoeui.ttf"]),
            family(
                "Selawik",
                Match::MetricCompatible,
                &["selawik-regular.ttf", "selawk.ttf"],
            ),
            family("Open Sans", Match::Similar, &["opensans-regular.ttf"]),
            NOTO_SANS,
            DEJAVU_SANS,
            LIBERATION_SANS_SIMILAR,
            ARIAL_SIMILAR,
        ],
    },
    SystemFont {
        names: &["calibri"],
        candidates: &[
            family("Calibri", Match::Original, &["calibri.ttf"]),
            family("Carlito", Match::MetricCompatible, &["carlito-regular.ttf"]),
            NOTO_SANS,
            DEJAVU_SANS,
            LIBERATION_SANS_SIMILAR,
            ARIAL_SIMILAR,
        ],
    },
    SystemFont {
        names: &["verdana", "tahoma", "trebuchet", "trebuchetms"],
        candidates: &[
            family(
                "Verdana/Tahoma/Trebuchet MS",
                Match::Original,
                &[
                    "verdana.ttf",
                    "tahoma.ttf",
                    "trebuc.ttf",
                    "trebuchet ms.ttf",
                ],
            ),
            DEJAVU_SANS,
            NOTO_SANS,
            LIBERATION_SANS_SIMILAR,
        ],
    },
    SystemFont {
        names: &["timesnewroman", "times"],
        candidates: &[
            family(
                "Times New Roman",
                Match::Original,
                &["times.ttf", "times new roman.ttf"],
            ),
            family(
                "Liberation Serif",
                Match::MetricCompatible,
                &["liberationserif-regular.ttf"],
            ),
            family("Tinos", Match::MetricCompatible, &["tinos-regular.ttf"]),
            DEJAVU_SERIF,
            NOTO_SERIF,
        ],
    },
    SystemFont {
        names: &["cambria"],
        candidates: &[
            family("Cambria", Match::Original, &["cambria.ttf"]),
            family("Caladea", Match::MetricCompatible, &["caladea-regular.ttf"]),
            LIBERATION_SERIF_SIMILAR,
            DEJAVU_SERIF,
            NOTO_SERIF,
            GEORGIA_SIMILAR,
        ],
    },
    SystemFont {
        names: &["georgia"],
        candidates: &[
            family("Georgia", Match::Original, &["georgia.ttf"]),
            family("Gelasio", Match::MetricCompatible, &["gelasio-regular.ttf"]),
            LIBERATION_SERIF_SIMILAR,
            DEJAVU_SERIF,
            NOTO_SERIF,
        ],
    },
    SystemFont {
        names: &["couriernew", "courier"],
        candidates: &[
            family(
                "Courier New",
                Match::Original,
                &["cour.ttf", "courier new.ttf"],
            ),
            family(
                "Liberation Mono",
                Match::MetricCompatible,
                &["liberationmono-regular.ttf"],
            ),
            family("Cousine", Match::MetricCompatible, &["cousine-regular.ttf"]),
            DEJAVU_MONO,
            NOTO_MONO,
        ],
    },
    SystemFont {
        // No free metric clone of Consolas exists; any monospace keeps the grid.
        names: &["consolas"],
        candidates: &[
            family("Consolas", Match::Original, &["consola.ttf"]),
            DEJAVU_MONO,
            LIBERATION_MONO_SIMILAR,
            NOTO_MONO,
            COURIER_NEW_SIMILAR,
        ],
    },
];

/// Lazily indexed system font files of one scene load.
pub(crate) struct SystemFonts {
    roots: Vec<PathBuf>,
    index: OnceCell<BTreeMap<String, PathBuf>>,
    /// Fonts whose selection was already reported: a live text layer resolves
    /// its font again on every string change and must not flood the warnings.
    reported: RefCell<BTreeSet<String>>,
    reported_rejections: RefCell<BTreeSet<PathBuf>>,
}

impl SystemFonts {
    /// The host's system font directories; nothing is read until a lookup.
    pub(crate) fn host() -> Self {
        Self::with_roots(HOST_ROOTS.get().cloned().unwrap_or_default())
    }

    /// Explicit roots, for tests and other hosts.
    pub(crate) fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self {
            roots,
            index: OnceCell::new(),
            reported: RefCell::new(BTreeSet::new()),
            reported_rejections: RefCell::new(BTreeSet::new()),
        }
    }

    /// Reads the first admissible candidate for `font` (`systemfont_<name>`).
    ///
    /// # Errors
    /// Unsupported for an unknown name or when no candidate is installed and valid.
    pub(crate) fn resolve(&self, font: &str, asset: &str) -> Result<Vec<u8>, ContentError> {
        let entry = lookup(font)
            .ok_or_else(|| unsupported(asset, format!("unknown system font {font}")))?;
        let index = self.index.get_or_init(|| self.scan());
        for candidate in entry.candidates {
            for file in candidate.files {
                let Some(path) = index.get(*file) else {
                    continue;
                };
                let admitted = read_font_file(path).and_then(|bytes| {
                    crate::text::check_font(&bytes)?;
                    Ok(bytes)
                });
                match admitted {
                    Ok(bytes) => {
                        if !self.reported.borrow_mut().insert(font.to_owned()) {
                            return Ok(bytes);
                        }
                        crate::warning::warn(
                            asset,
                            format!(
                                "{font} -> {} ({}, {})",
                                path.display(),
                                candidate.name,
                                candidate.kind.describe()
                            ),
                        );
                        return Ok(bytes);
                    }
                    Err(error) => {
                        let mut reported = self.reported_rejections.borrow_mut();
                        if reported.contains(path) {
                            continue;
                        }
                        reported.insert(path.clone());
                        crate::warning::warn(
                            asset,
                            format!("{font}: skipped {}: {error}", path.display()),
                        );
                    }
                }
            }
        }
        let tried: Vec<_> = entry.candidates.iter().map(|c| c.name).collect();
        Err(unsupported(
            asset,
            format!(
                "system font {font}: no installed substitute (tried {})",
                tried.join(", ")
            ),
        ))
    }

    /// Maps wanted lowercase file names to the first path in sorted traversal.
    fn scan(&self) -> BTreeMap<String, PathBuf> {
        let wanted: BTreeSet<&str> = TABLE
            .iter()
            .flat_map(|font| font.candidates)
            .flat_map(|family| family.files.iter().copied())
            .collect();
        let mut found = BTreeMap::new();
        let mut budget = MAX_ENTRIES;
        let roots: Vec<PathBuf> = self
            .roots
            .iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .collect();
        for root in &roots {
            walk(root, &roots, 0, &wanted, &mut found, &mut budget);
        }
        if budget == 0 {
            crate::warning::warn(
                "system fonts",
                "font directory scan stopped at its entry limit",
            );
        }
        found
    }
}

fn lookup(font: &str) -> Option<&'static SystemFont> {
    let name = font.strip_prefix("systemfont_")?;
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    let normalized: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    TABLE
        .iter()
        .find(|font| font.names.contains(&normalized.as_str()))
}

fn walk(
    dir: &Path,
    roots: &[PathBuf],
    depth: usize,
    wanted: &BTreeSet<&str>,
    found: &mut BTreeMap<String, PathBuf>,
    budget: &mut usize,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if depth < MAX_DEPTH {
                walk(&path, roots, depth + 1, wanted, found, budget);
            }
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if !wanted.contains(name.as_str()) || found.contains_key(&name) {
            continue;
        }
        // A symlinked file is admitted only when it stays inside a font root.
        let path = if kind.is_symlink() {
            match std::fs::canonicalize(&path) {
                Ok(target) if roots.iter().any(|root| target.starts_with(root)) => target,
                _ => continue,
            }
        } else if kind.is_file() {
            path
        } else {
            continue;
        };
        found.insert(name, path);
    }
}

/// Host font files are outside the project namespace: no symlink at the leaf,
/// a regular file and a bounded read.
pub(super) fn read_font_file(path: &Path) -> Result<Vec<u8>, ContentError> {
    use std::io::Read;
    let read = || -> std::io::Result<Vec<u8>> {
        let file = crate::fs_beneath::open_host_file_nofollow(path)?;
        let info = file.metadata()?;
        if !info.is_file() || info.len() > FONT_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "font is not a bounded regular file",
            ));
        }
        let mut bytes = Vec::new();
        file.take(FONT_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > FONT_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "font grew past limit",
            ));
        }
        Ok(bytes)
    };
    read().map_err(|source| ContentError::Io {
        asset: "host text font".into(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FONT: &[u8] = include_bytes!("../../../../fixtures/fonts/dejavu-sans/DejaVuSans.ttf");
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-system-font-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(root)
        }
        fn put(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path.canonicalize().unwrap()
        }
        fn fonts(&self) -> SystemFonts {
            SystemFonts::with_roots(vec![self.0.clone()])
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn resolve(fonts: &SystemFonts, font: &str) -> (Result<Vec<u8>, ContentError>, Vec<String>) {
        let (result, warnings) = crate::collect_warnings(|| fonts.resolve(font, "scene.json"));
        (result, warnings.into_iter().map(|w| w.message).collect())
    }

    #[test]
    fn metric_substitute_is_chosen_and_reported_with_its_path() {
        let root = Root::new();
        let path = root.put("liberation/LiberationSans-Regular.ttf", FONT);
        root.put("dejavu/DejaVuSans.ttf", FONT);
        let (bytes, warnings) = resolve(&root.fonts(), "systemfont_arial");
        assert_eq!(bytes.unwrap(), FONT);
        assert_eq!(
            warnings,
            [format!(
                "systemfont_arial -> {} (Liberation Sans, metric-compatible substitute)",
                path.display()
            )]
        );
    }

    #[test]
    fn original_file_wins_case_insensitively_over_substitutes() {
        let root = Root::new();
        root.put("liberation/LiberationSans-Regular.ttf", FONT);
        let path = root.put("TTF/ARIAL.TTF", FONT);
        let (bytes, warnings) = resolve(&root.fonts(), "systemfont_Arial");
        assert!(bytes.is_ok());
        assert!(
            warnings[0].contains(&path.display().to_string()),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("original font"));
    }

    #[test]
    fn rejected_candidate_is_skipped_with_a_warning() {
        let root = Root::new();
        let rejected = root.put("a/arial.ttf", b"not a font");
        let path = root.put("b/LiberationSans-Regular.ttf", FONT);
        let fonts = root.fonts();
        let (bytes, warnings) = resolve(&fonts, "systemfont_arial");
        assert_eq!(bytes.unwrap(), FONT);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings[0].contains(&format!("skipped {}:", rejected.display())),
            "{warnings:?}"
        );
        assert!(warnings[1].contains(&path.display().to_string()));

        let (bytes, warnings) = resolve(&fonts, "systemfont_arial");
        assert_eq!(bytes.unwrap(), FONT);
        assert!(warnings.is_empty(), "{warnings:?}");

        let (bytes, warnings) = resolve(&fonts, "systemfont_helvetica");
        assert_eq!(bytes.unwrap(), FONT);
        assert_eq!(
            warnings,
            [format!(
                "systemfont_helvetica -> {} (Liberation Sans, metric-compatible substitute)",
                path.display()
            )]
        );
    }

    #[test]
    fn similar_fallback_and_monospace_classes_follow_the_table() {
        let root = Root::new();
        root.put("x/DejaVuSans.ttf", FONT);
        root.put("x/DejaVuSansMono.ttf", FONT);
        let fonts = root.fonts();
        let (_, warnings) = resolve(&fonts, "systemfont_segoe");
        assert!(warnings[0].contains("DejaVu Sans, similar substitute"));
        let (_, warnings) = resolve(&fonts, "systemfont_consolas");
        assert!(warnings[0].contains("DejaVu Sans Mono"));
    }

    #[test]
    fn macos_supplemental_fonts_are_found_by_their_full_names() {
        // The file names macOS ships in /System/Library/Fonts/Supplemental.
        let root = Root::new();
        let times = root.put("Supplemental/Times New Roman.ttf", FONT);
        let courier = root.put("Supplemental/Courier New.ttf", FONT);
        let arial = root.put("Supplemental/Arial.ttf", FONT);
        let georgia = root.put("Supplemental/Georgia.ttf", FONT);
        let trebuchet = root.put("Supplemental/Trebuchet MS.ttf", FONT);
        let fonts = root.fonts();
        for (font, path, choice) in [
            (
                "systemfont_timesnewroman",
                &times,
                "Times New Roman, original font",
            ),
            (
                "systemfont_couriernew",
                &courier,
                "Courier New, original font",
            ),
            ("systemfont_helvetica", &arial, "Arial, original font"),
            (
                "systemfont_trebuchetms",
                &trebuchet,
                "Verdana/Tahoma/Trebuchet MS, original font",
            ),
            (
                "systemfont_segoe",
                &arial,
                "Arial, similar substitute, metrics differ",
            ),
            (
                "systemfont_calibri",
                &arial,
                "Arial, similar substitute, metrics differ",
            ),
            (
                "systemfont_cambria",
                &georgia,
                "Georgia, similar substitute, metrics differ",
            ),
            (
                "systemfont_consolas",
                &courier,
                "Courier New, similar substitute, metrics differ",
            ),
        ] {
            let (bytes, warnings) = resolve(&fonts, font);
            assert!(bytes.is_ok(), "{font}");
            assert_eq!(
                warnings,
                [format!("{font} -> {} ({choice})", path.display())],
                "{font}"
            );
        }
    }

    #[test]
    fn free_substitutes_still_come_before_the_macos_last_resorts() {
        let root = Root::new();
        root.put("Supplemental/Arial.ttf", FONT);
        let dejavu = root.put("dejavu/DejaVuSans.ttf", FONT);
        let (_, warnings) = resolve(&root.fonts(), "systemfont_segoe");
        assert!(
            warnings[0].contains(&dejavu.display().to_string()),
            "{warnings:?}"
        );
    }

    #[test]
    fn missing_and_unknown_fonts_are_unsupported_not_errors() {
        let root = Root::new();
        root.put("x/unrelated.ttf", FONT);
        for font in ["systemfont_arial", "systemfont_cambria"] {
            let (result, _) = resolve(&root.fonts(), font);
            match result {
                Err(ContentError::Unsupported { feature, .. }) => {
                    assert!(feature.contains("no installed substitute"), "{feature}");
                }
                other => panic!("{font}: {other:?}"),
            }
        }
        for font in ["systemfont_wingdings", "systemfont_", "arial"] {
            let (result, _) = resolve(&root.fonts(), font);
            assert!(
                matches!(result, Err(ContentError::Unsupported { .. })),
                "{font}"
            );
        }
        let (result, _) = resolve(&SystemFonts::with_roots(Vec::new()), "systemfont_arial");
        assert!(matches!(result, Err(ContentError::Unsupported { .. })));
    }

    #[test]
    fn symlink_leaving_the_font_roots_is_ignored() {
        let root = Root::new();
        let outside = Root::new();
        let target = outside.put("LiberationSans-Regular.ttf", FONT);
        std::fs::create_dir_all(root.0.join("l")).unwrap();
        std::os::unix::fs::symlink(&target, root.0.join("l/LiberationSans-Regular.ttf")).unwrap();
        let (result, _) = resolve(&root.fonts(), "systemfont_arial");
        assert!(matches!(result, Err(ContentError::Unsupported { .. })));
        // The same link is admitted when its target is inside a searched root.
        let both = SystemFonts::with_roots(vec![root.0.clone(), outside.0.clone()]);
        let (result, warnings) = resolve(&both, "systemfont_arial");
        assert!(result.is_ok());
        assert!(warnings[0].contains(&target.display().to_string()));
    }
}
