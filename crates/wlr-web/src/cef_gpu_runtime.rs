//! Fixed trusted CEF projection with the Vulkan loader adjacent to ANGLE.
use super::{Layout, SystemLibrary, find_library, unavailable};
use crate::WebError;
use rustix::fs::{Mode, OFlags, ResolveFlags};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

// Native trusted runtime mounts, not authored assets or resource buffers.
const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_LOADER: u64 = 16 * 1024 * 1024;
const FILES: [&str; 10] = [
    "libcef.so",
    "icudtl.dat",
    "resources.pak",
    "chrome_100_percent.pak",
    "chrome_200_percent.pak",
    "v8_context_snapshot.bin",
    "libEGL.so",
    "libGLESv2.so",
    "libvk_swiftshader.so",
    "vk_swiftshader_icd.json",
];

/// The system `libvulkan.so.1`, found like the dynamic loader's default search
/// ([`super::find_library`]) and retained read-only through config/recovery.
pub(super) fn open_system_loader(layout: &Layout) -> Result<SystemLibrary, WebError> {
    let loader = find_library(layout, "libvulkan.so.1")?
        .ok_or_else(|| unavailable("system Vulkan loader libvulkan.so.1 not found"))?;
    let metadata = loader.file.metadata()?;
    if metadata.len() == 0 || metadata.len() > MAX_LOADER {
        return Err(unavailable(
            "Vulkan loader must be a bounded trusted regular file",
        ));
    }
    Ok(loader)
}

fn regular(root: &File, name: &str) -> Result<File, WebError> {
    let file = File::from(
        rustix::fs::openat2(
            root,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(std::io::Error::from)?,
    );
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return Err(unavailable(
            "projected CEF resource must be a regular file <=512MiB",
        ));
    }
    Ok(file)
}

fn bind(
    command: &mut Command,
    files: &mut Vec<File>,
    file: File,
    name: &str,
) -> Result<(), WebError> {
    // New descriptor owner is consumed by the existing final-Command handoff.
    // Mounts do not consume file bytes/offsets; no resource clone/buffering.
    let file = crate::cef_session::high_file(file)?;
    command
        .arg("--ro-bind-fd")
        .arg(file.as_raw_fd().to_string())
        .arg(format!("/runtime/{name}"));
    files.push(file);
    Ok(())
}

pub(super) fn mount(
    command: &mut Command,
    runtime: &Path,
    loader: &File,
) -> Result<Vec<File>, WebError> {
    let root = File::from(
        rustix::fs::open(
            runtime,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    command.args(["--dir", "/runtime"]);
    // Exactly10 required regular files + optional sandbox + locales + loader.
    let mut files = Vec::with_capacity(13);
    for name in FILES {
        bind(command, &mut files, regular(&root, name)?, name)?;
    }
    match rustix::fs::statat(
        &root,
        "chrome-sandbox",
        rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
    ) {
        Ok(_) => bind(
            command,
            &mut files,
            regular(&root, "chrome-sandbox")?,
            "chrome-sandbox",
        )?,
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(std::io::Error::from(error).into()),
    }
    let locales = File::from(
        rustix::fs::openat2(
            &root,
            "locales",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(std::io::Error::from)?,
    );
    bind(command, &mut files, locales, "locales")?;
    bind(command, &mut files, loader.try_clone()?, "libvulkan.so.1")?;
    command.args(["--symlink", "libvulkan.so.1", "/runtime/libvulkan.so"]);
    // /runtime is a directory in the private root, not a mountpoint. Existing
    // session final --remount-ro / protects it and this alias after all setup;
    // every projected resource above is already an individual readonly mount.
    Ok(files)
}

#[cfg(test)]
#[path = "cef_gpu_runtime_tests.rs"]
mod tests;
