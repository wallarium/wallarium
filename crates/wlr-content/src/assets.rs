use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{File, Metadata};
use std::io::Read;
use std::ops::Range;
use std::path::{Component, Path};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use crate::fs_beneath::{self, ChangeStamp, OpenError};
use crate::{ContentError, Limits, invalid};

/// Encoded bytes of one asset, shared between its readers and the snapshot.
pub(crate) type AssetBytes = Arc<Vec<u8>>;

/// The asset namespace of one load: project files, then packages, then shared
/// assets. The first read of a name settles what the name is for every view of
/// the same load (see [`Snapshot`]).
pub(crate) struct Assets {
    sources: Arc<Sources>,
    /// `None` reads the sources anew every time, for an owner that outlives the load.
    snapshot: Option<Arc<Mutex<Snapshot>>>,
    pub limits: Limits,
    animation_diagnostics: Option<Mutex<AnimationDiagnostics>>,
}

struct Sources {
    root: File,
    shared: Option<File>,
    /// Mounted packages in lookup order: `scene.pkg`, then `gifscene.pkg`.
    packages: Vec<Package>,
}

/// Assets up to this size (sources, JSON, small textures) share one budget and
/// larger payloads another, so that textures cannot push out the shaders and
/// definitions a load reads most often.
const SMALL_ASSET_BYTES: usize = 1 << 20;
const SMALL_HELD_BYTES: usize = 16 << 20;
const LARGE_HELD_BYTES: usize = 32 << 20;

/// Enough of an asset's start for the fixed header of a TEX.
const HEAD_BYTES: usize = 64;

/// What every name read so far turned out to be. Failures are not recorded:
/// they repeat or end the load. Names come from content already in memory, so
/// only the payloads need a bound. Each name is settled on its own: files of an
/// unpacked project that is being updated may come from before and after it.
#[derive(Default)]
struct Snapshot {
    names: BTreeMap<String, Option<Seen>>,
    small_held: usize,
    large_held: usize,
}

impl Snapshot {
    /// Charges a payload to its budget; false when it does not fit.
    fn retain(&mut self, bytes: usize) -> bool {
        let (held, budget) = if bytes <= SMALL_ASSET_BYTES {
            (&mut self.small_held, SMALL_HELD_BYTES)
        } else {
            (&mut self.large_held, LARGE_HELD_BYTES)
        };
        let fits = bytes <= budget - *held;
        if fits {
            *held += bytes;
        }
        fits
    }
}

struct Seen {
    source: Source,
    len: u64,
    /// The first [`HEAD_BYTES`] of the asset, kept even when the payload is not.
    head: Vec<u8>,
    /// `None` once the payload is not retained: a repeated read goes to
    /// `source`, which refuses a file that is no longer the one first read.
    bytes: Option<AssetBytes>,
}

/// Where an asset was found, with what proves that a later read of the source
/// sees the same file. A package carries its own stamp.
#[derive(Clone, Copy)]
enum Source {
    Project(ChangeStamp),
    /// Index in [`Sources::packages`].
    Package(usize),
    Shared(ChangeStamp),
}

impl Source {
    fn origin(self) -> &'static str {
        match self {
            Self::Project(_) => "project",
            Self::Package(_) => "package",
            Self::Shared(_) => "shared",
        }
    }

    /// Applies one caller's bound to an asset of `len` bytes from this source.
    fn check_limit(self, name: &str, len: u64, limit: usize) -> Result<(), ContentError> {
        match self {
            Self::Project(_) | Self::Shared(_) => check_file_length(name, len, limit),
            Self::Package(_) => check_entry_length(name, len, limit),
        }
    }
}

impl Sources {
    fn read(&self, name: &str, limit: usize) -> Result<Option<(Vec<u8>, Source)>, ContentError> {
        if let Some((data, stamp)) = read_stamped_file(&self.root, name, limit)? {
            return Ok(Some((data, Source::Project(stamp))));
        }
        for (index, package) in self.packages.iter().enumerate() {
            if let Some(data) = package.read(name, limit)? {
                return Ok(Some((data, Source::Package(index))));
            }
        }
        if let Some(root) = &self.shared
            && let Some((data, stamp)) = read_stamped_file(root, name, limit)?
        {
            return Ok(Some((data, Source::Shared(stamp))));
        }
        Ok(None)
    }

    /// Reads again an asset whose payload the snapshot does not retain.
    fn read_again(
        &self,
        name: &str,
        limit: usize,
        source: Source,
    ) -> Result<Vec<u8>, ContentError> {
        let (root, expected) = match source {
            Source::Project(stamp) => (Some(&self.root), stamp),
            Source::Shared(stamp) => (self.shared.as_ref(), stamp),
            Source::Package(index) => {
                return self.packages[index]
                    .read(name, limit)?
                    .ok_or_else(|| invalid(name, CHANGED));
            }
        };
        root.map(|root| read_stamped_file(root, name, limit))
            .transpose()?
            .flatten()
            .filter(|(_, stamp)| *stamp == expected)
            .map(|(data, _)| data)
            .ok_or_else(|| invalid(name, CHANGED))
    }
}

fn lock(snapshot: &Mutex<Snapshot>) -> MutexGuard<'_, Snapshot> {
    snapshot
        .lock()
        .expect("asset snapshot is only updated after a completed read")
}

fn head(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(HEAD_BYTES)].to_vec()
}

const CHANGED: &str = "asset changed during preparation";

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
            sources: Arc::new(Sources {
                root,
                shared,
                packages,
            }),
            snapshot: Some(Arc::default()),
            limits,
            animation_diagnostics: None,
        })
    }

    /// Another view of the same load: same sources and snapshot, own limits
    /// and diagnostics.
    pub(crate) fn view(&self, limits: Limits) -> Self {
        Self {
            sources: Arc::clone(&self.sources),
            snapshot: self.snapshot.clone(),
            limits,
            animation_diagnostics: None,
        }
    }

    /// Ends this view's part in the load: later reads see the sources as they
    /// are then, and the snapshot goes with the last view that uses it.
    pub(crate) fn into_live(self) -> Self {
        Self {
            snapshot: None,
            ..self
        }
    }

    pub fn read(&self, name: &str) -> Result<AssetBytes, ContentError> {
        self.read_with_origin(name).map(|(bytes, _)| bytes)
    }

    /// The first [`HEAD_BYTES`] of an asset (all of a shorter one). Once the
    /// load has read the asset this never reads it again.
    pub(crate) fn read_head(&self, name: &str) -> Result<Vec<u8>, ContentError> {
        if let Some(snapshot) = &self.snapshot
            && let Some(Some(seen)) = lock(snapshot).names.get(name)
        {
            seen.source
                .check_limit(name, seen.len, self.limits.asset_bytes)?;
            return Ok(seen.head.clone());
        }
        self.read(name).map(|bytes| head(&bytes))
    }

    pub(crate) fn read_with_origin(
        &self,
        name: &str,
    ) -> Result<(AssetBytes, &'static str), ContentError> {
        self.read_with_origin_bounded(name, self.limits.asset_bytes)
    }

    pub(crate) fn read_with_origin_bounded(
        &self,
        name: &str,
        limit: usize,
    ) -> Result<(AssetBytes, &'static str), ContentError> {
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
    ) -> Result<Option<(AssetBytes, &'static str)>, ContentError> {
        let _trace = crate::load_trace::span(crate::load_trace::Phase::PackageRead);
        let limit = limit.min(self.limits.asset_bytes);
        validate_name(name)?;
        let Some(snapshot) = &self.snapshot else {
            let found = self.sources.read(name, limit)?;
            return Ok(found.map(|(data, source)| (Arc::new(data), source.origin())));
        };
        // Held across the I/O, so that two threads cannot settle one name twice.
        let mut snapshot = lock(snapshot);
        match snapshot.names.get(name) {
            None => {
                let Some((data, source)) = self.sources.read(name, limit)? else {
                    snapshot.names.insert(name.to_owned(), None);
                    return Ok(None);
                };
                let data = Arc::new(data);
                let bytes = snapshot.retain(data.capacity()).then(|| Arc::clone(&data));
                let seen = Seen {
                    source,
                    len: data.len() as u64,
                    head: head(&data),
                    bytes,
                };
                snapshot.names.insert(name.to_owned(), Some(seen));
                Ok(Some((data, source.origin())))
            }
            Some(None) => Ok(None),
            Some(Some(Seen {
                source, len, bytes, ..
            })) => {
                source.check_limit(name, *len, limit)?;
                let data = match bytes {
                    Some(bytes) => Arc::clone(bytes),
                    None => Arc::new(self.sources.read_again(name, limit, *source)?),
                };
                Ok(Some((data, source.origin())))
            }
        }
    }

    /// Resolve an encoded media source without reading or allocating its payload.
    ///
    /// `None` when absent from every authorized source. Path, length and I/O
    /// failures remain errors.
    pub fn media_range_optional(
        &self,
        name: &str,
    ) -> Result<Option<OwnedMediaRange>, ContentError> {
        validate_name(name)?;
        if let Some(file) = open_file(&self.sources.root, name, MEDIA_SOURCE_BYTES as usize)? {
            return OwnedMediaRange::whole_file(file, name).map(Some);
        }
        if let Some((package, range)) = self
            .sources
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
            return OwnedMediaRange::new(file, range.start, len, package.stamp, name).map(Some);
        }
        if let Some(root) = &self.sources.shared
            && let Some(file) = open_file(root, name, MEDIA_SOURCE_BYTES as usize)?
        {
            return OwnedMediaRange::whole_file(file, name).map(Some);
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
    Ok(open_bounded(root, name, limit)?.map(|(file, _)| file))
}

fn open_bounded(
    root: &File,
    name: &str,
    limit: usize,
) -> Result<Option<(File, Metadata)>, ContentError> {
    match open_regular(root, name)? {
        Opened::Missing => Ok(None),
        Opened::NotRegular => Err(invalid(name, FILE_LIMIT)),
        Opened::Regular(file, metadata) => {
            check_file_length(name, metadata.len(), limit)?;
            Ok(Some((file, metadata)))
        }
    }
}

const FILE_LIMIT: &str = "not a regular file or exceeds byte limit";

fn check_file_length(name: &str, len: u64, limit: usize) -> Result<(), ContentError> {
    if len > limit as u64 {
        return Err(invalid(name, FILE_LIMIT));
    }
    Ok(())
}

pub(crate) fn read_file(
    root: &File,
    name: &str,
    limit: usize,
) -> Result<Option<Vec<u8>>, ContentError> {
    Ok(read_stamped_file(root, name, limit)?.map(|(data, _)| data))
}

/// Reads a whole file with the change stamp it was opened with.
fn read_stamped_file(
    root: &File,
    name: &str,
    limit: usize,
) -> Result<Option<(Vec<u8>, ChangeStamp)>, ContentError> {
    open_bounded(root, name, limit)?
        .map(|(file, metadata)| read_opened(&file, &metadata, name, limit))
        .transpose()
}

/// Reads an opened file whole and refuses one that changed since `opened`.
fn read_opened(
    file: &File,
    opened: &Metadata,
    name: &str,
    limit: usize,
) -> Result<(Vec<u8>, ChangeStamp), ContentError> {
    let io = |source| ContentError::Io {
        asset: name.into(),
        source,
    };
    let mut data = Vec::new();
    // Bounded by `limit`, which the length passed.
    data.try_reserve_exact(opened.len() as usize)
        .map_err(|_| invalid(name, "asset allocation failed"))?;
    file.take(limit as u64 + 1)
        .read_to_end(&mut data)
        .map_err(io)?;
    if data.len() > limit {
        return Err(invalid(name, "file grew beyond byte limit"));
    }
    // A file rewritten in place under the read would leave a mix of both contents.
    let stamp = ChangeStamp::of(opened);
    if ChangeStamp::of(&file.metadata().map_err(io)?) != stamp {
        return Err(invalid(name, CHANGED));
    }
    Ok((data, stamp))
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

#[derive(Clone)]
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
        let mut reader = PackageReader::new(&file, name, stamp.len);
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
        let base = reader.position();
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
        check_entry_length(name, length, limit)?;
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

fn check_entry_length(name: &str, len: u64, limit: usize) -> Result<(), ContentError> {
    if len > limit as u64 {
        return Err(invalid(name, "asset exceeds bounded read limit"));
    }
    Ok(())
}

/// Bytes of the package index read ahead at once.
const INDEX_BUFFER: usize = 64 << 10;

/// Buffered positional reader of the index at the start of a package.
struct PackageReader<'file> {
    name: &'static str,
    file: &'file File,
    len: u64,
    /// File offset just past `buffer`.
    read: u64,
    buffer: Vec<u8>,
    /// Bytes of `buffer` already taken.
    taken: usize,
}

impl<'file> PackageReader<'file> {
    fn new(file: &'file File, name: &'static str, len: u64) -> Self {
        Self {
            name,
            file,
            len,
            read: 0,
            buffer: Vec::new(),
            taken: 0,
        }
    }

    fn position(&self) -> u64 {
        self.read - (self.buffer.len() - self.taken) as u64
    }

    fn take(&mut self, mut bytes: &mut [u8]) -> Result<(), ContentError> {
        if bytes.len() as u64 > self.len - self.position() {
            return Err(invalid(self.name, "truncated package index"));
        }
        while !bytes.is_empty() {
            if self.taken == self.buffer.len() {
                self.fill()?;
            }
            let ready = &self.buffer[self.taken..];
            let count = ready.len().min(bytes.len());
            let (now, rest) = bytes.split_at_mut(count);
            now.copy_from_slice(&ready[..count]);
            self.taken += count;
            bytes = rest;
        }
        Ok(())
    }

    /// Replaces the consumed buffer with the next bytes of the file.
    fn fill(&mut self) -> Result<(), ContentError> {
        let ahead = (self.len - self.read).min(INDEX_BUFFER as u64) as usize;
        // Taken out, so that a failed read leaves no unread bytes behind.
        let mut buffer = std::mem::take(&mut self.buffer);
        self.taken = 0;
        buffer.resize(ahead, 0);
        let count = read_some_at(self.file, &mut buffer, self.read, self.name)?;
        buffer.truncate(count);
        self.buffer = buffer;
        self.read += count as u64;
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
        let count = read_some_at(file, bytes, offset, asset)?;
        offset = offset
            .checked_add(count as u64)
            .ok_or_else(|| invalid(asset, "byte offset overflow"))?;
        bytes = &mut bytes[count..];
    }
    Ok(())
}

/// One positional read of at least one byte into a non-empty buffer.
fn read_some_at(
    file: &File,
    bytes: &mut [u8],
    offset: u64,
    asset: &str,
) -> Result<usize, ContentError> {
    loop {
        match fs_beneath::read_at(file, bytes, offset) {
            Ok(0) => return Err(invalid(asset, "truncated package read")),
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => {
                return Err(ContentError::Io {
                    asset: asset.into(),
                    source,
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "assets_package_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "assets_media_range_tests.rs"]
mod media_range_tests;
