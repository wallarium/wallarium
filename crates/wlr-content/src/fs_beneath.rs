//! Anchored filesystem access to untrusted content trees, with one API on every OS.
//!
//! A content root is opened once as a directory handle; every later open is
//! resolved relative to that handle, never by re-joining a path string. The
//! guarantee is the same wherever it is implemented: the result is a regular
//! file beneath the root, reached without a symlink at any component and
//! without `..`. Where the guarantee cannot be given, opening fails with
//! [`OpenError::Unsupported`] instead of falling back to a weaker lookup.
//!
//! - Linux: `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS)`.
//!   A kernel without `openat2` (`ENOSYS`) is an explicit Unsupported error.
//! - Other Unix (macOS, BSD): one `openat(O_NOFOLLOW)` per component, each
//!   relative to the directory handle opened by the previous step
//!   (`O_DIRECTORY` for intermediate components). A rename racing the walk
//!   cannot redirect it outside the root: no step re-resolves a path string.
//! - Windows: one `NtOpenFile(FILE_OPEN_REPARSE_POINT, OBJ_DONT_REPARSE)` per
//!   component relative to the previous handle, refusing any reparse point
//!   (symlink, junction, mount point) by the attributes of the opened handle.
//!
//! The module also holds the other per-OS file primitives content relies on:
//! positional reads, file identity and change stamps.

use std::fs::{File, Metadata};
use std::io;

/// Why an anchored open did not produce a file.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// A component does not exist.
    NotFound,
    /// The path is not a plain relative path, or resolving it would cross a
    /// symlink or leave the root.
    Escapes,
    /// The target exists but is not a regular file.
    NotRegular,
    /// This OS (or kernel) cannot give the anchored-open guarantee.
    // Built on Linux (no openat2) and Windows; other unix always walk with openat.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    Unsupported(&'static str),
    /// Any other filesystem failure.
    Io(io::Error),
}

/// Kind of a directory entry, as reported without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum EntryKind {
    Directory,
    Symlink,
    Other,
}

/// One directory entry; `name` is raw OS bytes and never `.` or `..`.
#[derive(Debug)]
pub(crate) struct DirEntry {
    pub name: Vec<u8>,
    pub kind: EntryKind,
}

/// Splits a relative content path into its `/`-separated components.
///
/// Refuses absolute paths, empty components, `.`, `..`, backslashes and NUL:
/// the anchored walk accepts only plain names.
fn components(relative: &str) -> Result<Vec<&str>, OpenError> {
    if relative.is_empty() || relative.contains(['\\', '\0']) {
        return Err(OpenError::Escapes);
    }
    let parts: Vec<&str> = relative.split('/').collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == "..")
    {
        return Err(OpenError::Escapes);
    }
    Ok(parts)
}

#[cfg(unix)]
fn ensure_regular(file: File) -> Result<File, OpenError> {
    let metadata = file.metadata().map_err(OpenError::Io)?;
    if metadata.is_file() {
        Ok(file)
    } else {
        Err(OpenError::NotRegular)
    }
}

#[cfg(unix)]
pub(crate) use unix::{open_child_dir, open_host_file_nofollow, open_root, read_at, read_dir};
#[cfg(windows)]
pub(crate) use windows::{open_child_dir, open_host_file_nofollow, open_root, read_at, read_dir};

/// Opens regular file `relative` beneath `root` (see the module guarantee).
/// `relative` is `/`-separated plain components.
#[cfg(target_os = "linux")]
pub(crate) fn open_file(root: &File, relative: &str) -> Result<File, OpenError> {
    unix::open_file_openat2(root, relative)
}

/// Opens regular file `relative` beneath `root` (see the module guarantee).
/// `relative` is `/`-separated plain components.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn open_file(root: &File, relative: &str) -> Result<File, OpenError> {
    unix::open_file_stepwise(root, relative)
}

/// Opens regular file `relative` beneath `root` (see the module guarantee).
/// `relative` is `/`-separated plain components.
#[cfg(windows)]
pub(crate) fn open_file(root: &File, relative: &str) -> Result<File, OpenError> {
    windows::open_file(root, relative)
}

#[cfg(unix)]
mod unix {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use rustix::fs::{AtFlags, FileType, Mode, OFlags};
    use rustix::io::Errno;

    use super::{DirEntry, EntryKind, OpenError, components, ensure_regular};

    const DIRECTORY: OFlags = OFlags::RDONLY
        .union(OFlags::DIRECTORY)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::CLOEXEC);
    // NONBLOCK keeps opening a FIFO bounded; the opened fd is then checked.
    const LEAF: OFlags = OFlags::RDONLY
        .union(OFlags::NOFOLLOW)
        .union(OFlags::NONBLOCK)
        .union(OFlags::CLOEXEC);

    /// Opens a content root directory. The root path itself is trusted host
    /// input and may contain symlinks; only paths beneath it are anchored.
    pub(crate) fn open_root(path: &Path) -> Result<File, OpenError> {
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|errno| OpenError::Io(errno.into()))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn open_file_openat2(root: &File, relative: &str) -> Result<File, OpenError> {
        use rustix::fs::ResolveFlags;
        components(relative)?;
        let fd = rustix::fs::openat2(
            root,
            relative,
            LEAF,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|errno| match errno {
            Errno::NOENT => OpenError::NotFound,
            Errno::LOOP | Errno::XDEV => OpenError::Escapes,
            Errno::NOSYS => {
                OpenError::Unsupported("Linux openat2 is required for secure asset loading")
            }
            other => OpenError::Io(other.into()),
        })?;
        ensure_regular(File::from(fd))
    }

    /// Portable Unix walk: one `openat(O_NOFOLLOW)` per component.
    /// Compiled on Linux too, so its refusals are tested there.
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pub(super) fn open_file_stepwise(root: &File, relative: &str) -> Result<File, OpenError> {
        let parts = components(relative)?;
        let (leaf, directories) = parts.split_last().expect("components is never empty");
        let mut current: Option<OwnedFd> = None;
        for part in directories {
            let parent = current.as_ref().map_or(root.as_fd(), AsFd::as_fd);
            current = Some(step(parent, OsStr::new(part), DIRECTORY)?);
        }
        let parent = current.as_ref().map_or(root.as_fd(), AsFd::as_fd);
        ensure_regular(File::from(step(parent, OsStr::new(leaf), LEAF)?))
    }

    fn step(parent: BorrowedFd<'_>, name: &OsStr, flags: OFlags) -> Result<OwnedFd, OpenError> {
        match rustix::fs::openat(parent, name, flags, Mode::empty()) {
            Ok(fd) => Ok(fd),
            Err(Errno::NOENT) => Err(OpenError::NotFound),
            // O_NOFOLLOW on a symlink: ELOOP (Linux, macOS), EMLINK (FreeBSD).
            Err(Errno::LOOP | Errno::MLINK) => Err(OpenError::Escapes),
            // O_DIRECTORY | O_NOFOLLOW on a symlink may report ENOTDIR instead.
            // The refusal does not depend on this check; it only names the cause.
            Err(Errno::NOTDIR)
                if rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                    |stat| FileType::from_raw_mode(stat.st_mode) == FileType::Symlink,
                ) =>
            {
                Err(OpenError::Escapes)
            }
            Err(other) => Err(OpenError::Io(other.into())),
        }
    }

    /// Opens the single-component subdirectory `name` of `parent` without
    /// following a symlink.
    pub(crate) fn open_child_dir(parent: &File, name: &[u8]) -> Result<File, OpenError> {
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(OpenError::Escapes);
        }
        step(parent.as_fd(), OsStr::from_bytes(name), DIRECTORY).map(File::from)
    }

    /// Lists `dir` without following symlinks; `.` and `..` are skipped.
    pub(crate) fn read_dir(dir: &File) -> io::Result<impl Iterator<Item = io::Result<DirEntry>>> {
        let entries = rustix::fs::Dir::read_from(dir)?;
        Ok(entries.filter_map(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(errno) => return Some(Err(errno.into())),
            };
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                return None;
            }
            let kind = match entry.file_type() {
                FileType::Directory => EntryKind::Directory,
                FileType::Symlink => EntryKind::Symlink,
                _ => EntryKind::Other,
            };
            Some(Ok(DirEntry {
                name: name.to_vec(),
                kind,
            }))
        }))
    }

    /// Opens a host file (outside any content root) without following a
    /// symlink at the leaf; bounded for a FIFO.
    pub(crate) fn open_host_file_nofollow(path: &Path) -> io::Result<File> {
        Ok(File::from(rustix::fs::open(path, LEAF, Mode::empty())?))
    }

    /// Reads at `offset` without using or moving the file cursor.
    pub(crate) fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(file, buffer, offset)
    }
}

/// Checks one Windows path component and encodes it as UTF-16 for `NtOpenFile`.
///
/// Besides the portable refusals of [`components`] it refuses `:` (an NTFS
/// alternate stream such as `name::$DATA`, or the `dir:$I30:$INDEX_ALLOCATION`
/// alias of a directory) and `/`, and a name too long for a `UNICODE_STRING`.
/// Pure, so it is tested on every OS.
#[cfg(any(windows, test))]
fn nt_component(name: &str) -> Result<Vec<u16>, OpenError> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0', ':']) {
        return Err(OpenError::Escapes);
    }
    let wide: Vec<u16> = name.encode_utf16().collect();
    // UNICODE_STRING lengths are u16 byte counts.
    if wide.len() > usize::from(u16::MAX / 2) {
        return Err(OpenError::Escapes);
    }
    Ok(wide)
}

/// Byte layout of `FILE_FULL_DIR_INFO` (checked against windows-sys on Windows).
#[cfg(any(windows, test))]
mod dir_info {
    pub(super) const NEXT_ENTRY_OFFSET: usize = 0;
    pub(super) const FILE_ATTRIBUTES: usize = 56;
    pub(super) const FILE_NAME_LENGTH: usize = 60;
    pub(super) const FILE_NAME: usize = 68;
    pub(super) const ATTRIBUTE_DIRECTORY: u32 = 0x10;
    pub(super) const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
}

/// Parses the `FILE_FULL_DIR_INFO` record at `offset` of a buffer filled by
/// `GetFileInformationByHandleEx`. Returns the entry (`None` for `.`/`..`) and
/// the offset of the next record. Every field is bounds-checked against the
/// buffer, so a malformed record is an error, never an out-of-bounds read.
///
/// Any reparse point (symlink, junction, mount point, cloud placeholder) is
/// reported as [`EntryKind::Symlink`]: callers skip it like a Unix symlink.
#[cfg(any(windows, test))]
fn parse_dir_info(buffer: &[u8], offset: usize) -> io::Result<(Option<DirEntry>, Option<usize>)> {
    let malformed = || io::Error::new(io::ErrorKind::InvalidData, "malformed directory record");
    let field = |at: usize, len: usize| -> io::Result<&[u8]> {
        let start = offset.checked_add(at).ok_or_else(malformed)?;
        let end = start.checked_add(len).ok_or_else(malformed)?;
        buffer.get(start..end).ok_or_else(malformed)
    };
    let u32_at = |at: usize| -> io::Result<u32> {
        let bytes = field(at, 4)?.try_into().expect("slice of four bytes");
        Ok(u32::from_le_bytes(bytes))
    };
    let next = u32_at(dir_info::NEXT_ENTRY_OFFSET)? as usize;
    let attributes = u32_at(dir_info::FILE_ATTRIBUTES)?;
    let name = field(
        dir_info::FILE_NAME,
        u32_at(dir_info::FILE_NAME_LENGTH)? as usize,
    )
    .ok()
    .filter(|name| name.len() % 2 == 0)
    .ok_or_else(malformed)?;
    let wide: Vec<u16> = name
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&unit| u16::from_le_bytes(unit))
        .collect();
    let name = String::from_utf16(&wide).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "directory entry name is not valid UTF-16",
        )
    })?;
    let following = match next {
        0 => None,
        step => Some(
            offset
                .checked_add(step)
                .filter(|&at| at < buffer.len())
                .ok_or_else(malformed)?,
        ),
    };
    if name == "." || name == ".." {
        return Ok((None, following));
    }
    let kind = if attributes & dir_info::ATTRIBUTE_REPARSE_POINT != 0 {
        EntryKind::Symlink
    } else if attributes & dir_info::ATTRIBUTE_DIRECTORY != 0 {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    Ok((
        Some(DirEntry {
            name: name.into_bytes(),
            kind,
        }),
        following,
    ))
}

/// Windows: one `NtOpenFile` per component relative to the handle opened by
/// the previous step (`OBJECT_ATTRIBUTES.RootDirectory`), the same walk as
/// the portable Unix one. Pattern: Rust std 1.100
/// `library/std/src/sys/fs/windows/remove_dir_all.rs` (`open_link_no_reparse`,
/// the CVE-2022-21658 fix).
///
/// - Each name is one component (no separator), so there is no intermediate
///   component the kernel could resolve on its own.
/// - `FILE_OPEN_REPARSE_POINT` opens a reparse point itself instead of
///   following it, and the opened handle is then refused when its attributes
///   say reparse point — the analogue of `O_NOFOLLOW`.
/// - `OBJ_DONT_REPARSE` is a second barrier. A system that rejects it
///   (`STATUS_INVALID_PARAMETER`) gets an explicit Unsupported error, not a
///   retry without it.
/// - Lookup is case-insensitive (`OBJ_CASE_INSENSITIVE`), as Win32 opens are.
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::Path;

    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, NtOpenFile,
    };
    use windows_sys::Win32::Foundation::{
        ERROR_NO_MORE_FILES, HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
        RtlNtStatusToDosError, STATUS_FILE_IS_A_DIRECTORY, STATUS_INVALID_PARAMETER,
        STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
        STATUS_REPARSE_POINT_ENCOUNTERED, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FULL_DIR_INFO,
        FILE_GENERIC_READ, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileAttributeTagInfo,
        FileFullDirectoryInfo, FileFullDirectoryRestartInfo, FileIdInfo,
        GetFileInformationByHandleEx, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    use super::{DirEntry, OpenError, components, dir_info, nt_component, parse_dir_info};

    // The portable parser hard-codes the record layout; keep it honest.
    const _: () = {
        assert!(
            std::mem::offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset)
                == dir_info::NEXT_ENTRY_OFFSET
        );
        assert!(
            std::mem::offset_of!(FILE_FULL_DIR_INFO, FileAttributes) == dir_info::FILE_ATTRIBUTES
        );
        assert!(
            std::mem::offset_of!(FILE_FULL_DIR_INFO, FileNameLength) == dir_info::FILE_NAME_LENGTH
        );
        assert!(std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName) == dir_info::FILE_NAME);
        assert!(FILE_ATTRIBUTE_DIRECTORY == dir_info::ATTRIBUTE_DIRECTORY);
        assert!(FILE_ATTRIBUTE_REPARSE_POINT == dir_info::ATTRIBUTE_REPARSE_POINT);
    };

    const DIRECTORY_ACCESS: u32 =
        FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    #[derive(Clone, Copy)]
    enum Want {
        Directory,
        File,
    }

    /// Opens a content root directory. The root path itself is trusted host
    /// input and may traverse reparse points; only paths beneath it are anchored.
    pub(crate) fn open_root(path: &Path) -> Result<File, OpenError> {
        let root = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(OpenError::Io)?;
        let attributes = attribute_tag(&root).map_err(OpenError::Io)?;
        if attributes.FileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(OpenError::Io(io::ErrorKind::NotADirectory.into()));
        }
        Ok(root)
    }

    pub(super) fn open_file(root: &File, relative: &str) -> Result<File, OpenError> {
        let parts = components(relative)?;
        let (leaf, directories) = parts.split_last().expect("components is never empty");
        let mut current: Option<File> = None;
        for part in directories {
            let parent = current.as_ref().unwrap_or(root);
            current = Some(step(parent, part, Want::Directory)?);
        }
        step(current.as_ref().unwrap_or(root), leaf, Want::File)
    }

    /// Opens the single-component subdirectory `name` of `parent` without
    /// following a reparse point. `name` is UTF-8, as [`read_dir`] reports it.
    pub(crate) fn open_child_dir(parent: &File, name: &[u8]) -> Result<File, OpenError> {
        let name = std::str::from_utf8(name).map_err(|_| OpenError::Escapes)?;
        step(parent, name, Want::Directory)
    }

    fn step(parent: &File, name: &str, want: Want) -> Result<File, OpenError> {
        let wide = nt_component(name)?;
        let bytes = u16::try_from(wide.len() * 2).expect("nt_component bounds the length");
        let object_name = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_ptr().cast_mut(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).expect("small struct"),
            RootDirectory: parent.as_raw_handle() as HANDLE,
            ObjectName: &object_name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            SecurityDescriptor: std::ptr::null(),
            SecurityQualityOfService: std::ptr::null(),
        };
        let (access, kind) = match want {
            Want::Directory => (DIRECTORY_ACCESS, FILE_DIRECTORY_FILE),
            Want::File => (FILE_GENERIC_READ, FILE_NON_DIRECTORY_FILE),
        };
        let options = FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | kind;
        let mut handle: HANDLE = std::ptr::null_mut();
        let mut status_block = IO_STATUS_BLOCK::default();
        // SAFETY: every pointer refers to a live local for the whole call:
        // `attributes` points to `object_name`, whose buffer is `wide`
        // (`bytes` long, read only); `RootDirectory` is the open handle
        // borrowed from `parent`. `handle` and `status_block` are writable
        // outputs of the right types.
        let status: NTSTATUS = unsafe {
            NtOpenFile(
                &mut handle,
                access,
                &attributes,
                &mut status_block,
                SHARE,
                options,
            )
        };
        if status < 0 {
            return Err(match status {
                STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => OpenError::NotFound,
                STATUS_REPARSE_POINT_ENCOUNTERED => OpenError::Escapes,
                STATUS_FILE_IS_A_DIRECTORY => OpenError::NotRegular,
                STATUS_INVALID_PARAMETER => OpenError::Unsupported(
                    "anchored content access needs OBJ_DONT_REPARSE (Windows 10 or newer)",
                ),
                other => OpenError::Io(nt_error(other)),
            });
        }
        // SAFETY: NtOpenFile succeeded, so `handle` is a new handle that
        // nothing else owns; `File` takes ownership and closes it once.
        let file = unsafe { File::from_raw_handle(handle as _) };
        let tag = attribute_tag(&file).map_err(OpenError::Io)?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(OpenError::Escapes);
        }
        match want {
            Want::File if tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 => {
                Err(OpenError::NotRegular)
            }
            _ => Ok(file),
        }
    }

    fn nt_error(status: NTSTATUS) -> io::Error {
        // SAFETY: a pure status-code translation without pointers.
        let code = unsafe { RtlNtStatusToDosError(status) };
        io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(i32::MAX))
    }

    /// Reads one fixed-size information class of `file`.
    fn information<T: Default>(file: &File, class: i32) -> io::Result<T> {
        let mut value = T::default();
        let size = u32::try_from(size_of::<T>()).expect("information struct is small");
        // SAFETY: `value` is a writable `T` of exactly `size` bytes and `T` is
        // the windows-sys struct of `class` (callers pair them); the handle is
        // borrowed from `file` for the call.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle() as HANDLE,
                class,
                (&raw mut value).cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(value)
        }
    }

    fn attribute_tag(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
        information(file, FileAttributeTagInfo)
    }

    /// Volume serial number and 128-bit file id (`FILE_ID_INFO`).
    pub(super) fn file_id(file: &File) -> io::Result<(u64, u128)> {
        let info: FILE_ID_INFO = information(file, FileIdInfo)?;
        Ok((
            info.VolumeSerialNumber,
            u128::from_le_bytes(info.FileId.Identifier),
        ))
    }

    /// Lists `dir` without following reparse points; `.` and `..` are skipped.
    /// The listing restarts from the first entry and owns a duplicate handle.
    pub(crate) fn read_dir(dir: &File) -> io::Result<impl Iterator<Item = io::Result<DirEntry>>> {
        Ok(ReadDir {
            dir: dir.try_clone()?,
            buffer: vec![0u64; 1024].into_boxed_slice(),
            filled: 0,
            next: None,
            restart: true,
            done: false,
        })
    }

    struct ReadDir {
        dir: File,
        /// u64 storage keeps the records 8-byte aligned, as the API requires.
        buffer: Box<[u64]>,
        filled: usize,
        next: Option<usize>,
        restart: bool,
        done: bool,
    }

    impl ReadDir {
        fn bytes(&self) -> &[u8] {
            let all: &[u8] = words_as_bytes(&self.buffer);
            &all[..self.filled]
        }

        fn fill(&mut self) -> io::Result<bool> {
            let class = if self.restart {
                FileFullDirectoryRestartInfo
            } else {
                FileFullDirectoryInfo
            };
            self.restart = false;
            let size = u32::try_from(self.buffer.len() * 8).expect("8 KiB buffer");
            // SAFETY: the buffer is writable, 8-byte aligned and `size` bytes
            // long; the handle is a directory opened for listing.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    self.dir.as_raw_handle() as HANDLE,
                    class,
                    self.buffer.as_mut_ptr().cast::<c_void>(),
                    size,
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    Ok(false)
                } else {
                    Err(error)
                };
            }
            self.filled = self.buffer.len() * 8;
            self.next = Some(0);
            Ok(true)
        }
    }

    /// The buffer as bytes, without `unsafe` at the call site.
    fn words_as_bytes(words: &[u64]) -> &[u8] {
        // SAFETY: u8 has no alignment or validity requirements and the slice
        // covers exactly the bytes of `words`, borrowed for the same lifetime.
        unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), words.len() * 8) }
    }

    impl Iterator for ReadDir {
        type Item = io::Result<DirEntry>;

        fn next(&mut self) -> Option<Self::Item> {
            loop {
                if let Some(offset) = self.next {
                    match parse_dir_info(self.bytes(), offset) {
                        Ok((entry, next)) => {
                            self.next = next;
                            if let Some(entry) = entry {
                                return Some(Ok(entry));
                            }
                            continue;
                        }
                        Err(error) => {
                            self.done = true;
                            self.next = None;
                            return Some(Err(error));
                        }
                    }
                }
                if self.done {
                    return None;
                }
                match self.fill() {
                    Ok(true) => {}
                    Ok(false) => {
                        self.done = true;
                        return None;
                    }
                    Err(error) => {
                        self.done = true;
                        return Some(Err(error));
                    }
                }
            }
        }
    }

    /// Opens a host file (outside any content root) without following a
    /// reparse point at the leaf.
    pub(crate) fn open_host_file_nofollow(path: &Path) -> io::Result<File> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let tag = attribute_tag(&file)?;
        if tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other("host file is a reparse point"));
        }
        Ok(file)
    }

    /// Positional read. Unlike Unix `pread`, it moves the file cursor; every
    /// content reader uses positional reads only, so the cursor is never relied on.
    pub(crate) fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(file, buffer, offset)
    }
}

/// Identity of an opened file or directory (same object, not same contents).
///
/// Security-relevant (preset cycles, root substitution checks), so it fails
/// closed where the OS or filesystem does not give a stable identity.
/// Unix: `st_dev`/`st_ino`. Windows: volume serial number and the 128-bit
/// file id (`FILE_ID_INFO`), which ReFS needs beyond the 64-bit file index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FileIdentity {
    device: u64,
    file: u128,
}

impl FileIdentity {
    /// # Errors
    /// The file's identity could not be read.
    pub(crate) fn of(file: &File) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            Ok(Self {
                device: metadata.dev(),
                file: u128::from(metadata.ino()),
            })
        }
        #[cfg(windows)]
        {
            let (device, file) = windows::file_id(file)?;
            Ok(Self { device, file })
        }
    }
}

/// Metadata that changes when an opened file is modified in place.
///
/// Detects ordinary edits of a retained file between two reads; it is not an
/// atomic snapshot. Unix compares identity, length, mtime and ctime with
/// nanoseconds. Elsewhere it is length and modification time only — weaker,
/// but this stamp guards consistency of decoded bytes, not the namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChangeStamp {
    len: u64,
    #[cfg(unix)]
    unix: [i64; 6],
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl ChangeStamp {
    pub(crate) fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                len: metadata.len(),
                // dev/ino are bit-preserving casts: compared for equality only.
                unix: [
                    metadata.dev() as i64,
                    metadata.ino() as i64,
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                ],
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        }
    }

    pub(crate) fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-content-beneath-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        fn root(&self) -> File {
            open_root(&self.0).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type Open = fn(&File, &str) -> Result<File, OpenError>;

    /// The platform `open_file` and the portable Unix walk, tested side by side.
    fn implementations() -> [(&'static str, Open); 2] {
        [
            ("open_file", open_file),
            ("stepwise", unix::open_file_stepwise),
        ]
    }

    fn read(file: File) -> Vec<u8> {
        use std::io::Read;
        let mut bytes = Vec::new();
        { file }.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn nested_regular_file_opens() {
        let temp = Temp::new();
        temp.file("a/b/c.txt", b"inside");
        for (name, open) in implementations() {
            let file = open(&temp.root(), "a/b/c.txt").unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(read(file), b"inside", "{name}");
        }
    }

    #[test]
    fn missing_component_is_not_found() {
        let temp = Temp::new();
        temp.file("a/x", b"");
        for (name, open) in implementations() {
            for path in ["missing", "a/missing", "missing/x"] {
                assert!(
                    matches!(open(&temp.root(), path), Err(OpenError::NotFound)),
                    "{name} {path}"
                );
            }
        }
    }

    #[test]
    fn traversal_absolute_and_empty_components_are_refused() {
        let outer = Temp::new();
        outer.file("secret", b"outside");
        outer.file("root/a/x", b"");
        let root = open_root(&outer.0.join("root")).unwrap();
        let absolute = outer.0.join("secret");
        let absolute = absolute.to_str().unwrap();
        for (name, open) in implementations() {
            for path in [
                "../secret",
                "a/../../secret",
                "a/../x",
                "./a/x",
                "a/./x",
                "a//x",
                "a/x/",
                "/a/x",
                absolute,
                "",
                "a\\x",
                "a\0x",
            ] {
                assert!(
                    matches!(open(&root, path), Err(OpenError::Escapes)),
                    "{name} {path:?}"
                );
            }
        }
    }

    #[test]
    fn symlink_in_the_middle_is_refused() {
        let outer = Temp::new();
        outer.file("outside/secret", b"outside");
        outer.file("root/inside/x", b"inside");
        let root_path = outer.0.join("root");
        symlink(outer.0.join("outside"), root_path.join("escape")).unwrap();
        // A symlink that stays inside the root is refused too (NO_SYMLINKS).
        symlink("inside", root_path.join("alias")).unwrap();
        let root = open_root(&root_path).unwrap();
        for (name, open) in implementations() {
            for path in ["escape/secret", "alias/x"] {
                assert!(
                    matches!(open(&root, path), Err(OpenError::Escapes)),
                    "{name} {path}"
                );
            }
        }
    }

    #[test]
    fn symlink_at_the_end_is_refused() {
        let outer = Temp::new();
        outer.file("secret", b"outside");
        outer.file("root/a/x", b"inside");
        let root_path = outer.0.join("root");
        symlink(outer.0.join("secret"), root_path.join("a/escape")).unwrap();
        symlink("x", root_path.join("a/alias")).unwrap();
        let root = open_root(&root_path).unwrap();
        for (name, open) in implementations() {
            for path in ["a/escape", "a/alias"] {
                assert!(
                    matches!(open(&root, path), Err(OpenError::Escapes)),
                    "{name} {path}"
                );
            }
        }
    }

    #[test]
    fn directory_and_fifo_are_not_regular() {
        let temp = Temp::new();
        temp.file("dir/x", b"");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            temp.0.join("fifo").as_path(),
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        for (name, open) in implementations() {
            for path in ["dir", "fifo"] {
                assert!(
                    matches!(open(&temp.root(), path), Err(OpenError::NotRegular)),
                    "{name} {path}"
                );
            }
        }
    }

    #[test]
    fn regular_file_in_the_middle_is_an_error_not_an_open() {
        let temp = Temp::new();
        temp.file("file", b"");
        for (name, open) in implementations() {
            assert!(
                matches!(open(&temp.root(), "file/x"), Err(OpenError::Io(_))),
                "{name}"
            );
        }
    }

    #[test]
    fn child_directory_refuses_symlinks_and_dot_names() {
        let outer = Temp::new();
        outer.file("root/sub/x", b"");
        outer.file("outside/x", b"");
        let root_path = outer.0.join("root");
        symlink(outer.0.join("outside"), root_path.join("link")).unwrap();
        let root = open_root(&root_path).unwrap();
        assert!(open_child_dir(&root, b"sub").is_ok());
        for name in [&b"link"[..], b".", b"..", b"", b"sub/x"] {
            assert!(
                matches!(open_child_dir(&root, name), Err(OpenError::Escapes)),
                "{name:?}"
            );
        }
    }

    #[test]
    fn listing_reports_kinds_without_dot_entries() {
        let temp = Temp::new();
        temp.file("dir/x", b"");
        temp.file("file", b"");
        symlink("file", temp.0.join("link")).unwrap();
        let mut entries: Vec<(Vec<u8>, EntryKind)> = read_dir(&temp.root())
            .unwrap()
            .map(|entry| entry.map(|entry| (entry.name, entry.kind)).unwrap())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            [
                (b"dir".to_vec(), EntryKind::Directory),
                (b"file".to_vec(), EntryKind::Other),
                (b"link".to_vec(), EntryKind::Symlink),
            ]
        );
    }

    #[test]
    fn host_file_open_refuses_a_symlink_leaf() {
        let temp = Temp::new();
        temp.file("font.ttf", b"x");
        symlink(temp.0.join("font.ttf"), temp.0.join("link.ttf")).unwrap();
        assert!(open_host_file_nofollow(&temp.0.join("font.ttf")).is_ok());
        assert!(open_host_file_nofollow(&temp.0.join("link.ttf")).is_err());
    }

    #[test]
    fn change_stamp_detects_an_in_place_edit() {
        let temp = Temp::new();
        temp.file("f", b"one");
        let file = File::open(temp.0.join("f")).unwrap();
        let before = ChangeStamp::of(&file.metadata().unwrap());
        assert_eq!(before, ChangeStamp::of(&file.metadata().unwrap()));
        std::fs::write(temp.0.join("f"), b"longer").unwrap();
        assert_ne!(before, ChangeStamp::of(&file.metadata().unwrap()));
    }
}

/// Windows name checks and directory-record parsing are pure; they run here on
/// every OS. The Windows open path itself is tested only on Windows (below).
#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn nt_component_refuses_streams_separators_and_dot_names() {
        for name in [
            "",
            ".",
            "..",
            "a:b",
            "file::$DATA",
            "dir:$I30:$INDEX_ALLOCATION",
            "a/b",
            "a\\b",
            "a\0b",
        ] {
            assert!(
                matches!(nt_component(name), Err(OpenError::Escapes)),
                "{name:?}"
            );
        }
        let too_long = "x".repeat(usize::from(u16::MAX / 2) + 1);
        assert!(matches!(nt_component(&too_long), Err(OpenError::Escapes)));
        assert_eq!(
            nt_component("a.txt").unwrap(),
            "a.txt".encode_utf16().collect::<Vec<_>>()
        );
        assert_eq!(nt_component("файл").unwrap().len(), 4);
        assert!(nt_component(&"x".repeat(usize::from(u16::MAX / 2))).is_ok());
    }

    /// One `FILE_FULL_DIR_INFO` record, padded to 8 bytes like the kernel's.
    fn record(name: &[u16], attributes: u32, last: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; dir_info::FILE_NAME];
        let name_bytes: Vec<u8> = name.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        bytes[dir_info::FILE_ATTRIBUTES..][..4].copy_from_slice(&attributes.to_le_bytes());
        bytes[dir_info::FILE_NAME_LENGTH..][..4]
            .copy_from_slice(&u32::try_from(name_bytes.len()).unwrap().to_le_bytes());
        bytes.extend_from_slice(&name_bytes);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        if !last {
            let next = u32::try_from(bytes.len()).unwrap();
            bytes[dir_info::NEXT_ENTRY_OFFSET..][..4].copy_from_slice(&next.to_le_bytes());
        }
        bytes
    }

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().collect()
    }

    #[test]
    fn directory_records_parse_kinds_and_skip_dot_entries() {
        let mut buffer = Vec::new();
        buffer.extend(record(&wide("."), dir_info::ATTRIBUTE_DIRECTORY, false));
        buffer.extend(record(&wide(".."), dir_info::ATTRIBUTE_DIRECTORY, false));
        buffer.extend(record(&wide("sub"), dir_info::ATTRIBUTE_DIRECTORY, false));
        // A junction is a directory with a reparse point: reported as a link.
        let junction = dir_info::ATTRIBUTE_DIRECTORY | dir_info::ATTRIBUTE_REPARSE_POINT;
        buffer.extend(record(&wide("junction"), junction, false));
        buffer.extend(record(
            &wide("link"),
            dir_info::ATTRIBUTE_REPARSE_POINT,
            false,
        ));
        buffer.extend(record(&wide("файл.txt"), 0x20, true));
        // The kernel fills less than the whole buffer; trailing bytes are junk.
        buffer.extend([0xAB; 40]);
        let mut entries = Vec::new();
        let mut next = Some(0);
        while let Some(offset) = next {
            let (entry, following) = parse_dir_info(&buffer, offset).unwrap();
            entries.extend(entry.map(|entry| (entry.name, entry.kind)));
            next = following;
        }
        assert_eq!(
            entries,
            [
                (b"sub".to_vec(), EntryKind::Directory),
                (b"junction".to_vec(), EntryKind::Symlink),
                (b"link".to_vec(), EntryKind::Symlink),
                ("файл.txt".as_bytes().to_vec(), EntryKind::Other),
            ]
        );
    }

    #[test]
    fn malformed_directory_records_are_errors() {
        let good = record(&wide("name"), 0, true);
        // Name length past the end of the buffer.
        let mut long_name = good.clone();
        long_name[dir_info::FILE_NAME_LENGTH..][..4].copy_from_slice(&1000u32.to_le_bytes());
        // Odd byte count cannot be UTF-16.
        let mut odd = good.clone();
        odd[dir_info::FILE_NAME_LENGTH..][..4].copy_from_slice(&3u32.to_le_bytes());
        // Next record past the end of the buffer.
        let mut far = good.clone();
        far[dir_info::NEXT_ENTRY_OFFSET..][..4].copy_from_slice(&4096u32.to_le_bytes());
        // A lone surrogate is not a name the content model can use.
        let surrogate = record(&[0xD800], 0, true);
        // Truncated header.
        let short = good[..dir_info::FILE_NAME - 1].to_vec();
        for (what, buffer) in [
            ("long name", long_name),
            ("odd", odd),
            ("far next", far),
            ("surrogate", surrogate),
            ("short", short),
        ] {
            assert!(parse_dir_info(&buffer, 0).is_err(), "{what}");
        }
        assert!(
            parse_dir_info(&good, good.len()).is_err(),
            "offset at the end"
        );
        assert!(
            parse_dir_info(&good, usize::MAX - 2).is_err(),
            "offset overflow"
        );
    }
}

/// The Windows open path. Compiled by the cross check; run only on Windows.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-content-beneath-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn file(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        fn root(&self) -> File {
            open_root(&self.0).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read(file: File) -> Vec<u8> {
        use std::io::Read;
        let mut bytes = Vec::new();
        { file }.read_to_end(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn nested_regular_file_opens_and_reads_at_offsets() {
        let temp = Temp::new();
        temp.file("a/b/c.txt", b"inside");
        let file = open_file(&temp.root(), "a/b/c.txt").unwrap();
        let mut buffer = [0u8; 3];
        assert_eq!(read_at(&file, &mut buffer, 3).unwrap(), 3);
        assert_eq!(&buffer, b"ide");
        assert_eq!(read(file), b"inside");
    }

    #[test]
    fn missing_traversal_and_streams_are_refused() {
        let outer = Temp::new();
        outer.file("secret", b"outside");
        outer.file("root/a/x", b"");
        let root = open_root(&outer.0.join("root")).unwrap();
        for path in ["missing", "a/missing", "missing/x"] {
            assert!(
                matches!(open_file(&root, path), Err(OpenError::NotFound)),
                "{path}"
            );
        }
        for path in [
            "../secret",
            "a/../x",
            "./a/x",
            "a//x",
            "/a/x",
            "a\\x",
            "a/x::$DATA",
            "C:x",
        ] {
            assert!(
                matches!(open_file(&root, path), Err(OpenError::Escapes)),
                "{path:?}"
            );
        }
    }

    #[test]
    fn directory_is_not_regular_and_file_in_the_middle_is_an_error() {
        let temp = Temp::new();
        temp.file("dir/x", b"");
        temp.file("file", b"");
        assert!(matches!(
            open_file(&temp.root(), "dir"),
            Err(OpenError::NotRegular)
        ));
        assert!(matches!(
            open_file(&temp.root(), "file/x"),
            Err(OpenError::Io(_))
        ));
    }

    /// Symlinks need Developer Mode or the symlink privilege; without them the
    /// test cannot build its fixture and says so instead of passing silently.
    #[test]
    fn symlinks_are_refused_in_the_middle_and_at_the_end() {
        let outer = Temp::new();
        outer.file("outside/secret", b"outside");
        outer.file("root/inside/x", b"inside");
        let root_path = outer.0.join("root");
        if let Err(error) =
            std::os::windows::fs::symlink_dir(outer.0.join("outside"), root_path.join("escape"))
        {
            panic!("cannot create a directory symlink (enable Developer Mode): {error}");
        }
        std::os::windows::fs::symlink_file(root_path.join("inside/x"), root_path.join("alias"))
            .unwrap();
        let root = open_root(&root_path).unwrap();
        for path in ["escape/secret", "alias"] {
            assert!(
                matches!(open_file(&root, path), Err(OpenError::Escapes)),
                "{path}"
            );
        }
        assert!(matches!(
            open_child_dir(&root, b"escape"),
            Err(OpenError::Escapes)
        ));
        assert!(open_host_file_nofollow(&root_path.join("alias")).is_err());
        assert!(open_host_file_nofollow(&root_path.join("inside/x")).is_ok());
    }

    #[test]
    fn listing_reports_kinds_without_dot_entries() {
        let temp = Temp::new();
        temp.file("dir/x", b"");
        temp.file("file", b"");
        let mut entries: Vec<(Vec<u8>, EntryKind)> = read_dir(&temp.root())
            .unwrap()
            .map(|entry| entry.map(|entry| (entry.name, entry.kind)).unwrap())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            [
                (b"dir".to_vec(), EntryKind::Directory),
                (b"file".to_vec(), EntryKind::Other),
            ]
        );
        let child = open_child_dir(&temp.root(), b"dir").unwrap();
        assert_eq!(read_dir(&child).unwrap().count(), 1);
    }

    #[test]
    fn identity_is_the_same_object_not_the_same_path() {
        let temp = Temp::new();
        temp.file("a/x", b"");
        temp.file("b/x", b"");
        let a = FileIdentity::of(&open_root(&temp.0.join("a")).unwrap()).unwrap();
        let again = FileIdentity::of(&open_child_dir(&temp.root(), b"a").unwrap()).unwrap();
        let b = FileIdentity::of(&open_root(&temp.0.join("b")).unwrap()).unwrap();
        assert_eq!(a, again);
        assert_ne!(a, b);
    }
}
