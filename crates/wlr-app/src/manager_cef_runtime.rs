//! Which CEF build a browser runtime directory holds.
//!
//! The helper works with one exact CEF build and refuses any other when it starts. `install.json`
//! may still name the runtime of an earlier release (an update with `--no-cef`, a directory
//! unpacked by hand), so the manager compares the build at admission. It reads the GNU build ID of
//! `libcef.so`: the linker writes it, stripping keeps it, and nothing has to be loaded.

use std::{
    fs::File,
    io::{Error, ErrorKind},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::Path,
};

/// The CEF release the browser helper is made for.
pub(crate) const VERSION: &str = "158.0.7";
/// The build ID of its `libcef.so`. `packaging/linux/packages/build.sh` compares it with the
/// official archive.
const BUILD_ID: [u8; 20] = [
    0xde, 0xaa, 0x37, 0xaa, 0x30, 0x77, 0x80, 0x6a, 0x61, 0x7f, 0x4f, 0xcd, 0x27, 0xb1, 0x1f, 0x22,
    0xe3, 0x17, 0xa6, 0x05,
];

/// The most program headers and note bytes a library is read for.
const MAX_HEADERS: u16 = 64;
const MAX_NOTES: u64 = 4096;
const HEADER_LEN: usize = 56;
const PT_NOTE: u32 = 4;
const NT_GNU_BUILD_ID: u32 = 3;

/// Whether the `libcef.so` in `runtime` is the build the helper needs.
pub(crate) fn is_expected(runtime: &Path) -> std::io::Result<bool> {
    let library = File::options()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(runtime.join("libcef.so"))?;
    let metadata = library.metadata()?;
    if !metadata.is_file() {
        return Err(Error::new(ErrorKind::InvalidData, "not a regular file"));
    }
    match build_id(&library, metadata.len()) {
        Ok(found) => Ok(found.as_deref() == Some(&BUILD_ID)),
        // Too short for its own headers: some other file, not a read failure.
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

/// Fills `buffer` from `offset` of a file of `length` bytes. An offset the file does not reach is
/// the end of the file however large it is; the system has other errors for those near 2^63.
fn read(file: &File, length: u64, buffer: &mut [u8], offset: u64) -> std::io::Result<()> {
    if offset
        .checked_add(buffer.len() as u64)
        .is_none_or(|end| end > length)
    {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    file.read_exact_at(buffer, offset)
}

/// The GNU build ID note of a 64-bit little-endian ELF file of `length` bytes; `None` when it has
/// none or is something else.
fn build_id(file: &File, length: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut header = [0; 64];
    read(file, length, &mut header, 0)?;
    if header[..6] != *b"\x7fELF\x02\x01" || u16_at(&header, 54) != HEADER_LEN as u16 {
        return Ok(None);
    }
    let table = u64_at(&header, 32);
    for index in 0..u16_at(&header, 56).min(MAX_HEADERS) {
        let Some(offset) = table.checked_add(u64::from(index) * HEADER_LEN as u64) else {
            return Ok(None);
        };
        let mut entry = [0; HEADER_LEN];
        read(file, length, &mut entry, offset)?;
        let size = u64_at(&entry, 32);
        if u32_at(&entry, 0) != PT_NOTE || size > MAX_NOTES {
            continue;
        }
        let mut notes = vec![0; size as usize];
        read(file, length, &mut notes, u64_at(&entry, 8))?;
        if let Some(found) = gnu_build_id(&notes) {
            return Ok(Some(found.to_vec()));
        }
    }
    Ok(None)
}

/// The build ID among the notes of one segment: name and description lengths, type, then both
/// padded to four bytes.
fn gnu_build_id(mut notes: &[u8]) -> Option<&[u8]> {
    while notes.len() >= 12 {
        let name_len = u32_at(notes, 0) as usize;
        let text_len = u32_at(notes, 4) as usize;
        let kind = u32_at(notes, 8);
        let name = notes.get(12..)?.get(..name_len)?;
        let text = notes.get(12 + name_len.next_multiple_of(4)..)?;
        if kind == NT_GNU_BUILD_ID && name == b"GNU\0" {
            return text.get(..text_len);
        }
        text.get(..text_len)?;
        notes = text.get(text_len.next_multiple_of(4)..)?;
    }
    None
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from(u32_at(bytes, at)) | u64::from(u32_at(bytes, at + 4)) << 32
}

/// A `libcef.so` that has only its headers and notes: a foreign note first, as in the real one,
/// then the build ID (the expected one, or another).
#[cfg(test)]
pub(crate) fn fixture_library(expected: bool) -> Vec<u8> {
    let mut id = BUILD_ID;
    if !expected {
        id[0] ^= 1;
    }
    let mut notes = Vec::new();
    for (name, kind, text) in [(&b"Other\0"[..], 9_u32, &[7; 5][..]), (b"GNU\0", 3, &id)] {
        notes.extend((name.len() as u32).to_le_bytes());
        notes.extend((text.len() as u32).to_le_bytes());
        notes.extend(kind.to_le_bytes());
        for part in [name, text] {
            notes.extend(part);
            notes.resize(notes.len().next_multiple_of(4), 0);
        }
    }
    let mut file = vec![0; 64 + 2 * HEADER_LEN];
    file[..6].copy_from_slice(b"\x7fELF\x02\x01");
    file[32..40].copy_from_slice(&64_u64.to_le_bytes());
    file[54..56].copy_from_slice(&(HEADER_LEN as u16).to_le_bytes());
    file[56..58].copy_from_slice(&2_u16.to_le_bytes());
    // The first program header stays PT_NULL.
    let entry = 64 + HEADER_LEN;
    let start = file.len() as u64;
    file[entry..entry + 4].copy_from_slice(&PT_NOTE.to_le_bytes());
    file[entry + 8..entry + 16].copy_from_slice(&start.to_le_bytes());
    file[entry + 32..entry + 40].copy_from_slice(&(notes.len() as u64).to_le_bytes());
    file.extend(notes);
    file
}

#[cfg(test)]
#[path = "../tests/manager/cef_runtime.rs"]
mod tests;
