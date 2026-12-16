use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{File, Metadata};
use std::io::Read;
use std::ops::Range;
use std::path::{Component, Path};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::fs_beneath::{self, OpenError};
use crate::{ContentError, Limits, invalid};

pub(crate) struct Assets {
    root: File,
    shared: Option<File>,
    /// Mounted packages in lookup order: `scene.pkg`, then `gifscene.pkg`.
    packages: Vec<Package>,
    pub limits: Limits,
    animation_diagnostics: Option<Mutex<AnimationDiagnostics>>,
}

#[derive(Default)]
struct AnimationDiagnostics {
    other: BTreeSet<String>,
    pass_constants: BTreeSet<String>,
}

/// Index of a pass's direct constant map in a diagnostic path.
pub(crate) fn pass_constants_index(path: &str) -> Option<usize> {
    let (index, field) = path.strip_prefix("passes[")?.split_once("].")?;
    if field != "constantshadervalues" {
        return None;
    }
    index.parse().ok()
}

impl Assets {
    pub fn open(root: &Path, shared: Option<&Path>, limits: Limits) -> Result<Self, ContentError> {
        let root = open_root(root, "project directory")?;
        let shared = shared
            .map(|path| open_root(path, "shared assets directory"))
            .transpose()?;
        // Upstream mounts both packages (a0ddce58, WallpaperApplication.cpp
        // setupAssetLocator); GIF-scene projects ship only `gifscene.pkg`.
        let mut packages = Vec::with_capacity(PACKAGE_NAMES.len());
        for name in PACKAGE_NAMES {
            match open_regular(&root, name)? {
                Opened::Missing => {}
                Opened::NotRegular => return Err(invalid(name, "not a regular file")),
                Opened::Regular(file, _) => packages.push(Package::parse(file, name)?),
            }
        }
        Ok(Self {
            root,
            shared,
            packages,
            limits,
            animation_diagnostics: None,
        })
    }

    pub fn read(&self, name: &str) -> Result<Vec<u8>, ContentError> {
        self.read_with_origin(name).map(|(bytes, _)| bytes)
    }

    pub(crate) fn read_with_origin(
        &self,
        name: &str,
    ) -> Result<(Vec<u8>, &'static str), ContentError> {
        self.read_with_origin_bounded(name, self.limits.asset_bytes)
    }

    pub(crate) fn read_with_origin_bounded(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, &'static str), ContentError> {
        self.read_optional_with_origin_bounded(name, limit)?
            .ok_or_else(|| {
                invalid(
                    name,
                    "asset not found in project, package, or shared assets",
                )
            })
    }

    /// Optional only when absent from every authorized source. I/O, length and
    /// path failures remain errors; callers must not turn malformed data into absence.
    pub(crate) fn read_optional_with_origin_bounded(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<Option<(Vec<u8>, &'static str)>, ContentError> {
        let _trace = crate::load_trace::span(crate::load_trace::Phase::PackageRead);
        let limit = limit.min(self.limits.asset_bytes);
        validate_name(name)?;
        if let Some(data) = read_file(&self.root, name, limit)? {
            return Ok(Some((data, "project")));
        }
        for package in &self.packages {
            if let Some(data) = package.read(name, limit)? {
                return Ok(Some((data, "package")));
            }
        }
        if let Some(root) = &self.shared
            && let Some(data) = read_file(root, name, limit)?
        {
            return Ok(Some((data, "shared")));
        }
        Ok(None)
    }

    /// Strict variant of [`Self::media_range_optional`]: absence is an error.
    #[cfg(test)]
    pub fn media_range(&self, name: &str) -> Result<OwnedMediaRange, ContentError> {
        self.media_range_optional(name)?.ok_or_else(|| {
            invalid(
                name,
                "asset not found in project, package, or shared assets",
            )
        })
    }

    /// Resolve an encoded media source without reading or allocating its payload.
    ///
    /// `None` when absent from every authorized source. Path, length and I/O
    /// failures remain errors.
    pub fn media_range_optional(
        &self,
        name: &str,
    ) -> Result<Option<OwnedMediaRange>, ContentError> {
        self.media_range_with_origin(name)
            .map(|found| found.map(|(range, _)| range))
    }

    /// [`Self::media_range_optional`] with the source that served the range,
    /// named as [`Self::read_with_origin`] names it.
    pub(crate) fn media_range_with_origin(
        &self,
        name: &str,
    ) -> Result<Option<(OwnedMediaRange, &'static str)>, ContentError> {
        validate_name(name)?;
        if let Some(file) = open_file(&self.root, name, MEDIA_SOURCE_BYTES as usize)? {
            return OwnedMediaRange::whole_file(file, name).map(|range| Some((range, "project")));
        }
        if let Some((package, range)) = self
            .packages
            .iter()
            .find_map(|package| package.entries.get(name).map(|range| (package, range)))
        {
            let len = range.end - range.start;
            check_media_length(name, len)?;
            // The duplicate owns only a capability to the already indexed inode.
            // It outlives Assets; positional reads never share a mutable cursor.
            let file = package
                .file
                .try_clone()
                .map_err(|source| ContentError::Io {
                    asset: name.into(),
                    source,
                })?;
            return OwnedMediaRange::new(file, range.start, len, package.stamp, name)
                .map(|range| Some((range, "package")));
        }
        if let Some(root) = &self.shared
            && let Some(file) = open_file(root, name, MEDIA_SOURCE_BYTES as usize)?
        {
            return OwnedMediaRange::whole_file(file, name).map(|range| Some((range, "shared")));
        }
        Ok(None)
    }

    pub fn json(&self, name: &str) -> Result<serde_json::Value, ContentError> {
        let value = self.json_deferring_pass_constants(name)?;
        self.diagnose_pass_constant_animations(name, &value);
        Ok(value)
    }

    pub(crate) fn json_deferring_pass_constants(
        &self,
        name: &str,
    ) -> Result<serde_json::Value, ContentError> {
        let (bytes, _) = self.read_with_origin_bounded(name, self.limits.json_bytes)?;
        let value = parse_json(&bytes, name)?;
        self.diagnose_other_property_animations(name, &value);
        Ok(value)
    }

    // Enabled by the scene loader after reading the scene itself, which has
    // its own layer-aware diagnostics.
    pub(crate) fn enable_animation_diagnostics(&mut self) {
        self.animation_diagnostics = Some(Mutex::default());
    }

    pub(crate) fn diagnose_other_property_animations(&self, name: &str, value: &serde_json::Value) {
        if !crate::warning::is_speculative()
            && let Some(reported) = &self.animation_diagnostics
        {
            let mut reported = reported
                .lock()
                .expect("animation diagnostic deduplication state is poisoned");
            if !reported.other.contains(name)
                && crate::property_animation::warn_unsupported_except(
                    value,
                    &mut String::new(),
                    name,
                    &|path| pass_constants_index(path).is_some(),
                )
            {
                reported.other.insert(name.to_owned());
            }
        }
    }

    pub(crate) fn diagnose_pass_constant_animations(&self, name: &str, value: &serde_json::Value) {
        if !crate::warning::is_speculative()
            && let Some(reported) = &self.animation_diagnostics
        {
            let mut reported = reported
                .lock()
                .expect("animation diagnostic deduplication state is poisoned");
            if reported.pass_constants.contains(name) {
                return;
            }
            let mut found = false;
            for (index, pass) in value["passes"].as_array().into_iter().flatten().enumerate() {
                if let Some(constants) = pass.get("constantshadervalues") {
                    found |= crate::property_animation::warn_unsupported(
                        constants,
                        &mut format!("passes[{index}].constantshadervalues"),
                        name,
                    );
                }
            }
            if found {
                reported.pass_constants.insert(name.to_owned());
            }
        }
    }
}

pub(crate) fn parse_json(bytes: &[u8], name: &str) -> Result<serde_json::Value, ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::Json);
    // Keep serde_json's recursion limit for untrusted assets.
    serde_json::from_slice(bytes).map_err(|error| invalid(name, format!("JSON: {error}")))
}

const MEDIA_SOURCE_BYTES: u64 = 128 << 20;

/// Package files mounted from the project root, in lookup order. A project
/// ships its assets packed when any of them exists.
pub const PACKAGE_NAMES: [&str; 2] = ["scene.pkg", "gifscene.pkg"];

/// An owned, bounded encoded media source resolved from the asset namespace.
///
/// The file and absolute range stay private. Relative reads never expose another
/// package entry. Resolution and duplication copy no payload. Metadata checks
/// detect ordinary changes, not an atomic snapshot of a concurrently mutable inode.
/// Callers apply cancellation/deadline checks around reads and retain ownership
/// until any in-flight filesystem operation has actually completed.
pub struct OwnedMediaRange {
    file: File,
    start: u64,
    len: u64,
    stamp: PackageStamp,
    name: String,
}

impl std::fmt::Debug for OwnedMediaRange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OwnedMediaRange")
            .field("name", &self.name)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl OwnedMediaRange {
    fn whole_file(file: File, name: &str) -> Result<Self, ContentError> {
        let stamp = PackageStamp::read_named(&file, name)?;
        Self::new(file, 0, stamp.len, stamp, name)
    }

    fn new(
        file: File,
        start: u64,
        len: u64,
        stamp: PackageStamp,
        name: &str,
    ) -> Result<Self, ContentError> {
        check_media_length(name, len)?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| invalid(name, "media range overflow"))?;
        if end > stamp.len {
            return Err(invalid(name, "media range extends beyond file"));
        }
        let source = Self {
            file,
            start,
            len,
            stamp,
            name: name.to_owned(),
        };
        source.verify_unchanged()?;
        Ok(source)
    }

    /// Encoded bytes in this range, independent of its enclosing file length.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the range has no encoded bytes; media admission belongs to the decoder.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Read at a relative byte offset, clipping the buffer at this range's EOF.
    ///
    /// As with a positional OS read, a successful read may fill only part of the buffer.
    /// Offset equal to len (or an empty buffer) returns zero after validation.
    /// No file cursor is changed. On error, discard any bytes written to the buffer.
    /// # Errors
    /// Invalid for an offset beyond the range, overflow, unexpected underlying EOF
    /// or an observed source change. Io preserves an underlying filesystem failure.
    pub fn read_at(&self, relative_offset: u64, buffer: &mut [u8]) -> Result<usize, ContentError> {
        if relative_offset > self.len {
            return Err(invalid(&self.name, "media offset exceeds range"));
        }
        self.verify_unchanged()?;
        let count = (self.len - relative_offset).min(buffer.len() as u64) as usize;
        let offset = self
            .start
            .checked_add(relative_offset)
            .ok_or_else(|| invalid(&self.name, "media offset overflow"))?;
        if count == 0 {
            return Ok(0);
        }
        let read = loop {
            match fs_beneath::read_at(&self.file, &mut buffer[..count], offset) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => {
                    break result.map_err(|source| ContentError::Io {
                        asset: self.name.to_owned(),
                        source,
                    })?;
                }
            }
        };
        if read == 0 {
            return Err(invalid(&self.name, "truncated media source"));
        }
        self.verify_unchanged()?;
        Ok(read)
    }

    /// Reads the whole range into memory through this range's change detection,
    /// so the bytes and every later window of it come from the same admitted file.
    /// # Errors
    /// Invalid for a range longer than `limit` or an observed source change; Io
    /// preserves an underlying filesystem failure.
    pub(crate) fn read_all(&self, limit: usize) -> Result<Vec<u8>, ContentError> {
        let len = usize::try_from(self.len)
            .ok()
            .filter(|len| *len <= limit)
            .ok_or_else(|| invalid(&self.name, "media source exceeds byte limit"))?;
        let mut bytes = vec![0; len];
        let mut filled = 0;
        while filled < len {
            filled += self.read_at(filled as u64, &mut bytes[filled..])?;
        }
        Ok(bytes)
    }

    /// Verify the admitted length/mtime against the same retained file descriptor.
    /// # Errors
    /// Invalid for an observed source change; Io for a metadata syscall failure.
    pub fn verify_unchanged(&self) -> Result<(), ContentError> {
        if PackageStamp::read_named(&self.file, &self.name)? != self.stamp {
            return Err(invalid(&self.name, "media source changed after resolution"));
        }
        Ok(())
    }

    /// Explicitly duplicate the owned FD capability without copying encoded bytes.
    ///
    /// A borrowed Scene consumer uses this to move a source into its preparation
    /// worker. Both descriptors retain the same inode and use positional reads.
    /// # Errors
    /// Invalid for an observed source change; Io if metadata or FD duplication fails.
    pub fn try_duplicate(&self) -> Result<Self, ContentError> {
        self.subrange(0, self.len)
    }

    /// Duplicate the owned FD capability onto a byte window inside this range.
    ///
    /// `relative_offset` and `len` are relative to this range; the result reads only
    /// that window, keeps this range's change detection and copies no encoded bytes.
    /// # Errors
    /// Invalid for overflow, a window beyond this range or an observed source change;
    /// Io if metadata or FD duplication fails.
    pub fn subrange(&self, relative_offset: u64, len: u64) -> Result<Self, ContentError> {
        let end = relative_offset
            .checked_add(len)
            .ok_or_else(|| invalid(&self.name, "media subrange overflow"))?;
        if end > self.len {
            return Err(invalid(&self.name, "media subrange extends beyond range"));
        }
        self.verify_unchanged()?;
        let file = self.file.try_clone().map_err(|source| ContentError::Io {
            asset: self.name.to_owned(),
            source,
        })?;
        // `start + self.len` was admitted against the file length, so the window start fits.
        Self::new(
            file,
            self.start + relative_offset,
            len,
            self.stamp,
            &self.name,
        )
    }
}

fn check_media_length(name: &str, len: u64) -> Result<(), ContentError> {
    if len > MEDIA_SOURCE_BYTES {
        return Err(invalid(name, "encoded media source exceeds 128 MiB"));
    }
    Ok(())
}

pub(crate) fn open_root(path: &Path, asset: &str) -> Result<File, ContentError> {
    fs_beneath::open_root(path).map_err(|error| match error {
        OpenError::Unsupported(feature) => crate::unsupported(asset, feature),
        OpenError::Io(source) => ContentError::Io {
            asset: asset.into(),
            source,
        },
        OpenError::NotFound | OpenError::Escapes | OpenError::NotRegular => {
            invalid(asset, "content root is not an openable directory")
        }
    })
}

/// What a name beneath the content root turned out to be.
pub(crate) enum Opened {
    Missing,
    /// A directory, device, FIFO or socket; the caller words the refusal.
    NotRegular,
    /// A regular file with the metadata already read for it.
    Regular(File, Metadata),
}

/// Opens a name beneath the root without any size limit; the caller decides
/// how a non-regular file is refused and how large a regular one may be.
pub(crate) fn open_regular(root: &File, name: &str) -> Result<Opened, ContentError> {
    validate_name(name)?;
    let file = match fs_beneath::open_file(root, name) {
        Ok(file) => file,
        Err(OpenError::NotFound) => return Ok(Opened::Missing),
        Err(OpenError::Escapes) => {
            return Err(invalid(
                name,
                "symlink or traversal leaves permitted asset namespace",
            ));
        }
        Err(OpenError::NotRegular) => return Ok(Opened::NotRegular),
        Err(OpenError::Unsupported(feature)) => return Err(crate::unsupported(name, feature)),
        Err(OpenError::Io(source)) => {
            return Err(ContentError::Io {
                asset: name.into(),
                source,
            });
        }
    };
    let metadata = file.metadata().map_err(|source| ContentError::Io {
        asset: name.into(),
        source,
    })?;
    if !metadata.is_file() {
        return Ok(Opened::NotRegular);
    }
    Ok(Opened::Regular(file, metadata))
}

pub(crate) fn open_file(
    root: &File,
    name: &str,
    limit: usize,
) -> Result<Option<File>, ContentError> {
    match open_regular(root, name)? {
        Opened::Missing => Ok(None),
        Opened::Regular(file, metadata) if metadata.len() <= limit as u64 => Ok(Some(file)),
        Opened::NotRegular | Opened::Regular(..) => {
            Err(invalid(name, "not a regular file or exceeds byte limit"))
        }
    }
}

pub(crate) fn read_file(
    root: &File,
    name: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, ContentError> {
    let Some(file) = open_file(root, name, limit)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|source| ContentError::Io {
            asset: name.into(),
            source,
        })?;
    if data.len() > limit {
        return Err(invalid(name, "file grew beyond byte limit"));
    }
    Ok(Some(data))
}

pub(crate) fn validate_name(name: &str) -> Result<(), ContentError> {
    if name.is_empty()
        || name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || name.len() > 1024
        || name.contains(['\\', '\0'])
        || Path::new(name)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(invalid(
            name,
            "expected a bounded relative asset path without traversal",
        ));
    }
    Ok(())
}

pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pub pos: usize,
    asset: &'a str,
}
impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8], asset: &'a str) -> Self {
        Self {
            data,
            pos: 0,
            asset,
        }
    }
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], ContentError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| invalid(self.asset, "byte offset overflow"))?;
        let bytes = self.data.get(self.pos..end).ok_or_else(|| {
            invalid(
                self.asset,
                format!("truncated at byte {}: need {len}", self.pos),
            )
        })?;
        self.pos = end;
        Ok(bytes)
    }
    pub fn u32(&mut self) -> Result<u32, ContentError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn magic(&mut self, expected: &[u8]) -> Result<(), ContentError> {
        if self.take(expected.len())? != expected {
            return Err(invalid(
                self.asset,
                format!("unexpected magic at byte {}", self.pos - expected.len()),
            ));
        }
        Ok(())
    }
}

// The opened inode remains authoritative even if the package is replaced by name.
// Metadata checks detect ordinary edits, not an atomic snapshot of a mutable file.
struct Package {
    name: &'static str,
    file: File,
    stamp: PackageStamp,
    entries: BTreeMap<String, Range<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackageStamp {
    len: u64,
    modified: SystemTime,
}

impl PackageStamp {
    fn read_named(file: &File, asset: &str) -> Result<Self, ContentError> {
        let metadata = file.metadata().map_err(|source| ContentError::Io {
            asset: asset.into(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(invalid(asset, "not a regular file"));
        }
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified().map_err(|source| ContentError::Io {
                asset: asset.into(),
                source,
            })?,
        })
    }
}

impl Package {
    fn parse(file: File, name: &'static str) -> Result<Self, ContentError> {
        let _trace = crate::load_trace::span(crate::load_trace::Phase::PackageRead);
        let stamp = PackageStamp::read_named(&file, name)?;
        let mut reader = PackageReader {
            name,
            file: &file,
            pos: 0,
            len: stamp.len,
        };
        // PKGV uses one relative-u32 entry layout, not a per-version dispatch.
        // The family header alone never admits an asset: validate the whole index.
        let header = reader.string()?;
        if !header.strip_prefix("PKGV").is_some_and(|version| {
            version.len() == 4 && version.bytes().all(|b| b.is_ascii_digit())
        }) {
            return Err(crate::unsupported(
                name,
                "package header outside PKGV four-digit layout family",
            ));
        }
        let count = reader.u32()? as usize;
        if count > 16_384 {
            return Err(invalid(name, "more than 16384 entries"));
        }
        // At most 16384 names of at most 1024 bytes, with fixed-size range metadata.
        // Payload size does not determine index allocation or admission.
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let entry_name = reader.string()?;
            validate_name(&entry_name)?;
            let offset = u64::from(reader.u32()?);
            let length = u64::from(reader.u32()?);
            let end = offset
                .checked_add(length)
                .ok_or_else(|| invalid(&entry_name, "package entry range overflow"))?;
            match entries.entry(entry_name) {
                Entry::Vacant(entry) => {
                    entry.insert(offset..end);
                }
                Entry::Occupied(entry) => {
                    return Err(invalid(entry.key(), "duplicate package entry"));
                }
            }
        }
        let base = reader.pos;
        for (entry_name, range) in &mut entries {
            range.start = base
                .checked_add(range.start)
                .ok_or_else(|| invalid(entry_name, "entry offset overflow"))?;
            range.end = base
                .checked_add(range.end)
                .ok_or_else(|| invalid(entry_name, "entry end overflow"))?;
            if range.end > stamp.len {
                return Err(invalid(entry_name, "package entry extends beyond file"));
            }
        }
        if PackageStamp::read_named(&file, name)? != stamp {
            return Err(invalid(name, "package changed while reading index"));
        }
        Ok(Self {
            name,
            file,
            stamp,
            entries,
        })
    }

    fn read(&self, name: &str, limit: usize) -> Result<Option<Vec<u8>>, ContentError> {
        let Some(range) = self.entries.get(name) else {
            return Ok(None);
        };
        let length = range.end - range.start;
        if length > limit as u64 {
            return Err(invalid(name, "asset exceeds bounded read limit"));
        }
        self.check_unchanged()?;
        // The bound above guarantees that conversion and allocation fit usize.
        let length = length as usize;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| invalid(name, "asset allocation failed"))?;
        bytes.resize(length, 0);
        read_exact_at(&self.file, &mut bytes, range.start, name)?;
        self.check_unchanged()?;
        Ok(Some(bytes))
    }

    fn check_unchanged(&self) -> Result<(), ContentError> {
        // A change in length or modification time invalidates the admitted index.
        if PackageStamp::read_named(&self.file, self.name)? != self.stamp {
            return Err(invalid(self.name, "package changed after indexing"));
        }
        Ok(())
    }
}

struct PackageReader<'file> {
    name: &'static str,
    file: &'file File,
    pos: u64,
    len: u64,
}

impl PackageReader<'_> {
    fn take(&mut self, bytes: &mut [u8]) -> Result<(), ContentError> {
        let end = self
            .pos
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid(self.name, "byte offset overflow"))?;
        if end > self.len {
            return Err(invalid(self.name, "truncated package index"));
        }
        read_exact_at(self.file, bytes, self.pos, self.name)?;
        self.pos = end;
        Ok(())
    }

    fn u32(&mut self) -> Result<u32, ContentError> {
        let mut bytes = [0; 4];
        self.take(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String, ContentError> {
        let length = self.u32()? as usize;
        if length > 1024 {
            return Err(invalid(self.name, "string exceeds 1024 bytes"));
        }
        let mut bytes = vec![0; length];
        self.take(&mut bytes)?;
        String::from_utf8(bytes).map_err(|e| invalid(self.name, format!("invalid UTF-8: {e}")))
    }
}

fn read_exact_at(
    file: &File,
    mut bytes: &mut [u8],
    mut offset: u64,
    asset: &str,
) -> Result<(), ContentError> {
    while !bytes.is_empty() {
        match fs_beneath::read_at(file, bytes, offset) {
            Ok(0) => return Err(invalid(asset, "truncated package read")),
            Ok(count) => {
                offset = offset
                    .checked_add(count as u64)
                    .ok_or_else(|| invalid(asset, "byte offset overflow"))?;
                bytes = &mut bytes[count..];
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(ContentError::Io {
                    asset: asset.into(),
                    source,
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "assets_package_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "assets_media_range_tests.rs"]
mod media_range_tests;
