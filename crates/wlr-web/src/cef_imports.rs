//! Selected preset files only: opaque same-origin routes never name host paths.
use std::{collections::BTreeMap, fs::File, io::Read, os::unix::fs::FileExt, path::Path};

use rustix::fs::{Mode, OFlags};
use wlr_content::{PropertySnapshot, ResolvedProject};

use crate::WebError;
use std::time::{Duration, Instant};

pub(crate) const ENV: &str = "WLR_CEF_IMPORTS";
pub(crate) const PREFIX: &str = "__wlr_imports_v1/";
pub(crate) const MAX_FILES: usize = 32;
pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RETAINED_BYTES: u64 = 32 * 1024 * 1024;
const PNG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug)]
struct Binding {
    raw: String,
    url: String,
}

/// Shared immutable capabilities are genuinely owned by config, active property
/// transfers and recovery. No directory or mutable host pathname is retained.
#[derive(Debug)]
pub(crate) struct RetainedImports {
    namespace: String,
    bindings: BTreeMap<String, Binding>,
    files: Vec<File>,
}
impl RetainedImports {
    pub fn open(project: &ResolvedProject) -> Result<Self, WebError> {
        let mut random = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let namespace = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let mut imports = Self {
            namespace,
            bindings: BTreeMap::new(),
            files: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut total = 0u64;
        for (key, definition) in project.properties().definitions() {
            if definition
                .authored()
                .get("type")
                .and_then(serde_json::Value::as_str)
                != Some("file")
            {
                continue;
            }
            let Some(value) = definition.value().filter(|value| !value.is_null()) else {
                continue;
            };
            let raw = value.as_str().ok_or(WebError::Unsupported(
                "file property requires a string, null or absent value",
            ))?;
            if raw.is_empty() {
                continue;
            }
            if imports.files.len() == MAX_FILES {
                return Err(WebError::Limit("more than32 selected preset imports"));
            }
            if !Path::new(raw)
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|extension| {
                    ["png", "jpg", "jpeg", "webp", "gif"]
                        .iter()
                        .any(|known| extension.eq_ignore_ascii_case(known))
                })
            {
                return Err(WebError::Unsupported(
                    "preset file delivery supports PNG/JPEG/static WebP/GIF only",
                ));
            }
            let origin = project
                .value_import_origin(key)
                .ok_or(WebError::Unsupported(
                    "nonempty file property requires its winning preset import origin",
                ))?;
            // Only Content's opaque, owner-checked capability can open the file.
            let file = project
                .open_import(origin, raw)
                .map_err(|error| WebError::Asset(format!("selected preset import: {error}")))?;
            total = total
                .checked_add(admit_selected(&file, deadline)?.0)
                .ok_or(WebError::Limit("preset import size overflow"))?;
            if total > MAX_RETAINED_BYTES {
                return Err(WebError::Limit("selected preset imports exceed32MiB"));
            }
            let url = route(&imports.namespace, imports.files.len());
            imports.bindings.insert(
                key.clone(),
                Binding {
                    raw: raw.to_owned(),
                    url,
                },
            );
            imports.files.push(file);
        }
        Ok(imports)
    }
    pub fn project_value(&self, key: &str, raw: &str) -> Result<&str, WebError> {
        self.bindings
            .get(key)
            .filter(|binding| binding.raw == raw)
            .map(|binding| binding.url.as_str())
            .ok_or(WebError::Unsupported(
                "new or changed file property requires resolved project relaunch",
            ))
    }
    pub fn specification(&self) -> Option<String> {
        (!self.files.is_empty()).then(|| format!("{}:{}", self.namespace, self.files.len()))
    }
    pub fn argument(&self) -> Option<String> {
        self.specification()
            .map(|spec| format!("--wlr-imports={spec}"))
    }
    pub fn files(&self) -> &[File] {
        &self.files
    }
    #[cfg(test)]
    pub fn mounted(&self) -> Result<MountedImports, WebError> {
        MountedImports::new(
            self.namespace.clone(),
            self.files
                .iter()
                .map(File::try_clone)
                .collect::<Result<_, _>>()?,
        )
    }
    /// A snapshot-only update can reuse the original raw binding, never authorize
    /// another path. Schema/key equality is checked separately before admission.
    pub fn check_snapshot(&self, snapshot: &PropertySnapshot) -> Result<(), WebError> {
        for (key, definition) in snapshot.definitions() {
            if definition
                .authored()
                .get("type")
                .and_then(serde_json::Value::as_str)
                == Some("file")
                && let Some(raw) = definition
                    .value()
                    .and_then(serde_json::Value::as_str)
                    .filter(|raw| !raw.is_empty())
            {
                self.project_value(key, raw)?;
            }
        }
        Ok(())
    }
}

fn route(namespace: &str, slot: usize) -> String {
    format!("/{PREFIX}{namespace}/{slot}.png")
}
pub(crate) fn mount_path(slot: usize) -> String {
    format!("/wlr-imports/{slot}")
}

/// Helper-owned read-only files from individual sandbox mounts, not preset roots.
#[derive(Debug)]
pub(crate) struct MountedImports {
    files: BTreeMap<String, MountedFile>,
}
#[derive(Debug)]
struct MountedFile {
    file: File,
    format: ImportFormat,
    // JPEG/WebP/GIF codec work occurs before CEF initialization, never in the UI HTTP tick.
    // Exact request-byte comparison preserves the admitted immutable content.
    prepared: Option<Vec<u8>>,
}
impl MountedImports {
    pub fn from_arguments(arguments: &[String]) -> Result<Option<Self>, WebError> {
        let mut matches = arguments
            .iter()
            .filter_map(|argument| argument.strip_prefix("--wlr-imports="));
        let Some(spec) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() || spec.len() > 36 {
            return Err(WebError::Limit(
                "duplicate or oversized preset import argument",
            ));
        }
        let catalogue = Catalogue::parse(spec)?;
        let count = catalogue.count();
        let namespace = catalogue.namespace();
        let files = (0..count)
            .map(|slot| {
                rustix::fs::open(
                    mount_path(slot).as_str(),
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map(File::from)
                .map_err(std::io::Error::from)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(namespace.to_owned(), files).map(Some)
    }
    fn new(namespace: String, files: Vec<File>) -> Result<Self, WebError> {
        if !valid_namespace(&namespace) || files.is_empty() || files.len() > MAX_FILES {
            return Err(WebError::Limit("invalid preset import namespace/count"));
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut total = 0u64;
        let mut mapped = BTreeMap::new();
        for (slot, file) in files.into_iter().enumerate() {
            let (size, format, prepared) = admit_selected(&file, deadline)?;
            total = total
                .checked_add(size)
                .ok_or(WebError::Limit("preset import size overflow"))?;
            if total > MAX_RETAINED_BYTES {
                return Err(WebError::Limit("selected preset imports exceed32MiB"));
            }
            mapped.insert(
                route(&namespace, slot)[1..].to_owned(),
                MountedFile {
                    file,
                    format,
                    prepared,
                },
            );
        }
        Ok(Self { files: mapped })
    }
    #[cfg(test)]
    pub fn read(&self, name: &str) -> Result<Option<Vec<u8>>, WebError> {
        self.read_with_mime(name)
            .map(|asset| asset.map(|(bytes, _)| bytes))
    }
    pub fn metadata_with_mime(&self, name: &str) -> Result<Option<(u64, &'static str)>, WebError> {
        let Some(selected) = self.files.get(name) else {
            return Ok(None);
        };
        let (size, format) = describe(&selected.file)?;
        if format != selected.format
            || selected
                .prepared
                .as_ref()
                .is_some_and(|bytes| bytes.len() as u64 != size)
        {
            return Err(WebError::Asset("selected preset image changed".into()));
        }
        // HEAD validates anchored metadata/magic only. GET still verifies complete
        // bytes against the prepared snapshot, including same-size mutation.
        Ok(Some((size, format.mime())))
    }
    pub fn read_with_mime(&self, name: &str) -> Result<Option<(Vec<u8>, &'static str)>, WebError> {
        let Some(selected) = self.files.get(name) else {
            return Ok(None);
        };
        let (size, format) = describe(&selected.file)?;
        if format != selected.format
            || selected
                .prepared
                .as_ref()
                .is_some_and(|bytes| bytes.len() as u64 != size)
        {
            return Err(WebError::Asset("selected preset image changed".into()));
        }
        let bytes = read_selected(&selected.file, size, format)?;
        if selected
            .prepared
            .as_ref()
            .is_some_and(|admitted| *admitted != bytes)
        {
            return Err(WebError::Asset(
                "selected preset prepared image content changed".into(),
            ));
        }
        Ok(Some((bytes, format.mime())))
    }
}
/// The same bounded catalogue parser protects helper mounts and renderer setup.
#[derive(Debug)]
pub(crate) struct Catalogue {
    namespace: String,
    count: usize,
}
impl Catalogue {
    pub fn parse(spec: &str) -> Result<Self, WebError> {
        if spec.len() > 36 {
            return Err(WebError::Limit("oversized import bridge catalogue"));
        }
        let (namespace, count_text) = spec
            .split_once(':')
            .ok_or(WebError::Limit("invalid preset import argument"))?;
        let count: usize = count_text
            .parse()
            .map_err(|_| WebError::Limit("invalid preset import count"))?;
        if !(1..=MAX_FILES).contains(&count)
            || count.to_string() != count_text
            || !valid_namespace(namespace)
        {
            return Err(WebError::Limit("invalid preset import namespace/count"));
        }
        Ok(Self {
            namespace: namespace.to_owned(),
            count,
        })
    }
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    pub fn count(&self) -> usize {
        self.count
    }
}
fn valid_namespace(namespace: &str) -> bool {
    namespace.len() == 32
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImportFormat {
    Png,
    Jpeg,
    WebP,
    Gif,
}
impl ImportFormat {
    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::WebP => "image/webp",
            Self::Gif => "image/gif",
        }
    }
}
fn describe(file: &File) -> Result<(u64, ImportFormat), WebError> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || !(8..=MAX_FILE_BYTES).contains(&metadata.len()) {
        return Err(WebError::Asset(
            "selected preset import must be a regular PNG/JPEG/static WebP/GIF within4MiB".into(),
        ));
    }
    let mut signature = [0; 8];
    file.read_exact_at(&mut signature, 0)?;
    let format = if &signature == PNG {
        ImportFormat::Png
    } else if signature.starts_with(&[0xff, 0xd8, 0xff]) {
        ImportFormat::Jpeg
    } else if signature.starts_with(b"GIF87a") || signature.starts_with(b"GIF89a") {
        ImportFormat::Gif
    } else if signature.starts_with(b"RIFF") && metadata.len() >= 12 {
        let mut kind = [0; 4];
        file.read_exact_at(&mut kind, 8)?;
        if &kind != b"WEBP" {
            return Err(WebError::Unsupported("selected RIFF import is not WebP"));
        }
        ImportFormat::WebP
    } else {
        return Err(WebError::Unsupported(
            "selected preset import is not PNG/JPEG/static WebP/GIF",
        ));
    };
    Ok((metadata.len(), format))
}
fn read_selected(file: &File, size: u64, expected: ImportFormat) -> Result<Vec<u8>, WebError> {
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0)?;
    let (after, format) = describe(file)?;
    if after != size
        || format != expected
        || (format == ImportFormat::Png && !bytes.starts_with(PNG))
        || (format == ImportFormat::Jpeg && !bytes.starts_with(&[0xff, 0xd8, 0xff]))
        || (format == ImportFormat::Gif
            && !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")))
        || (format == ImportFormat::WebP
            && (bytes.get(..4) != Some(b"RIFF") || bytes.get(8..12) != Some(b"WEBP")))
    {
        return Err(WebError::Asset(
            "selected preset image changed while reading".into(),
        ));
    }
    Ok(bytes)
}
fn admit_selected(
    file: &File,
    deadline: Instant,
) -> Result<(u64, ImportFormat, Option<Vec<u8>>), WebError> {
    let (size, format) = describe(file)?;
    let prepared = if matches!(
        format,
        ImportFormat::Jpeg | ImportFormat::WebP | ImportFormat::Gif
    ) {
        let bytes = read_selected(file, size, format)?;
        validate_prepared(&bytes, format, deadline)?;
        Some(bytes)
    } else {
        None
    };
    Ok((size, format, prepared))
}
fn validate_prepared(
    bytes: &[u8],
    format: ImportFormat,
    deadline: Instant,
) -> Result<(), WebError> {
    let asset = match format {
        ImportFormat::Jpeg => "selected preset JPEG",
        ImportFormat::Gif => "selected preset GIF",
        _ => "selected preset static WebP",
    };
    let mut checkpoint = || {
        if Instant::now() >= deadline {
            Err(wlr_content::ContentError::Cancelled {
                asset: asset.into(),
            })
        } else {
            Ok(())
        }
    };
    // Common preflights dimensions and budgets still output or all GIF frames
    // plus three scratch canvases. Only JPEG/WebP/GIF magic reaches it; PNG
    // policy stays unchanged. GIF bytes retain animation; WebP remains static-only.
    if format == ImportFormat::Jpeg {
        jpeg_complete(bytes, &mut || {
            checkpoint().map_err(|error| WebError::Asset(error.to_string()))
        })?;
    }
    let limits = wlr_content::Limits {
        asset_bytes: MAX_FILE_BYTES as usize,
        ..wlr_content::Limits::default()
    };
    wlr_content::decode_raw_image(bytes, asset, limits, &mut checkpoint)
        .map_err(|error| WebError::Asset(format!("{asset}: {error}")))?;
    Ok(())
}
// Container completion is checked separately: the underlying JPEG codec permits
// some incomplete streams. Scan all entropy bytes and length-bearing markers,
// including progressive scans; stuffed FF and restart markers stay in entropy.
fn jpeg_complete(
    bytes: &[u8],
    check: &mut impl FnMut() -> Result<(), WebError>,
) -> Result<(), WebError> {
    let invalid = || WebError::Asset("malformed or truncated selected preset JPEG".into());
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return Err(invalid());
    }
    let mut at = 2;
    let mut entropy = false;
    let mut scanned = false;
    let mut last = 0;
    loop {
        if at - last >= 16384 {
            check()?;
            last = at;
        }
        if entropy {
            while bytes.get(at).is_some_and(|byte| *byte != 0xff) {
                at += 1;
                if at - last >= 16384 {
                    check()?;
                    last = at;
                }
            }
        }
        if bytes.get(at) != Some(&0xff) {
            return Err(invalid());
        }
        at += 1;
        while bytes.get(at) == Some(&0xff) {
            at += 1;
        }
        let marker = *bytes.get(at).ok_or_else(invalid)?;
        at += 1;
        if entropy && (marker == 0 || (0xd0..=0xd7).contains(&marker)) {
            continue;
        }
        entropy = false;
        if marker == 0xd9 {
            check()?;
            return if scanned && at == bytes.len() {
                Ok(())
            } else {
                Err(invalid())
            };
        }
        if marker == 0 || marker == 0xd8 || (0xd0..=0xd7).contains(&marker) {
            return Err(invalid());
        }
        if marker == 1 {
            continue;
        }
        let length = bytes.get(at..at + 2).ok_or_else(invalid)?;
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if length < 2 {
            return Err(invalid());
        }
        at = at
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(invalid)?;
        if marker == 0xda {
            entropy = true;
            scanned = true;
        }
    }
}

#[cfg(test)]
mod jpeg_controls {
    use super::*;
    #[test]
    fn jpeg_prepare_deadline_and_container_completion_are_enforced() {
        let valid = crate::cef_preset_fixture::Fixture::jpeg();
        assert!(
            validate_prepared(
                &valid,
                ImportFormat::Jpeg,
                Instant::now() - Duration::from_secs(1)
            )
            .is_err()
        );
        let mut without_eoi = valid.clone();
        without_eoi.truncate(without_eoi.len() - 2);
        assert!(jpeg_complete(&without_eoi, &mut || Ok(())).is_err());
        let mut trailing = valid.clone();
        trailing.extend_from_slice(b"extra");
        assert!(jpeg_complete(&trailing, &mut || Ok(())).is_err());
        assert!(
            jpeg_complete(&valid, &mut || Err(WebError::Limit(
                "cancelled JPEG control"
            )))
            .is_err()
        );
        assert!(jpeg_complete(&valid, &mut || Ok(())).is_ok());
    }
}
