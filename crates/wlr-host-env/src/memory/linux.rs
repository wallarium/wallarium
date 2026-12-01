//! Memory readings from `/proc` and `/sys` (Linux).

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::Path;

use super::{
    DeviceVram, MAX_FDS, MAX_TREE_PROCESSES, MemoryPressure, ProcessGpuMemory, ProcessTreeMemory,
    Roots, SystemMemory,
};
use crate::SysError;
use crate::kernel_file::read_text;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// `/proc/meminfo` is about 1.5 KiB.
const MAX_MEMINFO: u64 = 16 << 10;
/// `/proc/pressure/memory` is two lines of about 70 bytes.
const MAX_PRESSURE: u64 = 4 << 10;
/// `smaps_rollup` is about 1 KiB.
const MAX_SMAPS_ROLLUP: u64 = 16 << 10;
/// One thread's `children`: up to 8 bytes per child.
const MAX_CHILDREN: u64 = 64 << 10;
/// One fdinfo entry; a DRM client's is 1–4 KiB. Larger entries (an epoll or
/// inotify descriptor with many watches) are not DRM clients and are skipped.
const MAX_FDINFO: u64 = 64 << 10;
/// A decimal `u64` sysfs attribute with its newline.
const MAX_SYSFS_U64: u64 = 32;
/// Threads walked per process for `children`.
const MAX_TASKS: usize = 4096;
/// Entries of `/sys/class/drm` (cards, connectors, render nodes).
const MAX_DRM_ENTRIES: usize = 256;

pub(super) fn system_memory(roots: &Roots) -> Result<SystemMemory, SysError> {
    let path = roots.proc.join("meminfo");
    let text = read_text(&path, MAX_MEMINFO)?;
    let field = |key| kib_field(&text, key).ok_or_else(|| malformed(&path, "meminfo field"));
    Ok(SystemMemory {
        total: field("MemTotal:")?,
        available: field("MemAvailable:")?,
    })
}

pub(super) fn memory_pressure(roots: &Roots) -> Result<Option<MemoryPressure>, SysError> {
    let path = roots.proc.join("pressure/memory");
    let text = match read_text(&path, MAX_PRESSURE) {
        Ok(text) => text,
        // No `/proc/pressure` without CONFIG_PSI; EOPNOTSUPP with `psi=0`.
        Err(SysError::Io { source, .. })
            if matches!(source.kind(), ErrorKind::NotFound | ErrorKind::Unsupported) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    text.lines()
        .find(|line| line.starts_with("some "))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|field| field.strip_prefix("avg10="))
        })
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|some_avg10| Some(MemoryPressure { some_avg10 }))
        .ok_or_else(|| malformed(&path, "memory pressure some avg10"))
}

pub(super) fn process_tree_memory(roots: &Roots, pid: u32) -> Result<ProcessTreeMemory, SysError> {
    let root_pss = pss(roots, pid)?;
    let (descendants, truncated) = descendants(roots, pid);
    let descendants_pss = descendants
        .iter()
        .filter_map(|&child| pss(roots, child).ok())
        .fold(0u64, u64::saturating_add);
    Ok(ProcessTreeMemory {
        root_pss,
        descendants_pss,
        descendants: descendants.len(),
        truncated,
    })
}

fn pss(roots: &Roots, pid: u32) -> Result<u64, SysError> {
    let path = roots.proc.join(format!("{pid}/smaps_rollup"));
    let text = read_text(&path, MAX_SMAPS_ROLLUP)?;
    kib_field(&text, "Pss:").ok_or_else(|| malformed(&path, "smaps_rollup Pss"))
}

/// Descendants of `root` through `task/*/children`, bounded; whether a bound
/// cut the walk. A process gone mid-walk contributes nothing.
fn descendants(roots: &Roots, root: u32) -> (Vec<u32>, bool) {
    let mut seen = BTreeSet::from([root]);
    let mut queue = vec![root];
    let mut found = Vec::new();
    let mut truncated = false;
    while let Some(pid) = queue.pop() {
        let Ok(tasks) = std::fs::read_dir(roots.proc.join(format!("{pid}/task"))) else {
            continue;
        };
        for (index, task) in tasks.flatten().enumerate() {
            if index >= MAX_TASKS {
                truncated = true;
                break;
            }
            let Ok(children) = read_text(&task.path().join("children"), MAX_CHILDREN) else {
                continue;
            };
            for child in children.split_whitespace().filter_map(|c| c.parse().ok()) {
                if found.len() >= MAX_TREE_PROCESSES {
                    return (found, true);
                }
                if seen.insert(child) {
                    found.push(child);
                    queue.push(child);
                }
            }
        }
    }
    (found, truncated)
}

pub(super) fn process_gpu_memory(roots: &Roots, pid: u32) -> Result<ProcessGpuMemory, SysError> {
    let dir = roots.proc.join(format!("{pid}/fdinfo"));
    let entries = std::fs::read_dir(&dir).map_err(|e| SysError::io(&dir, e))?;
    let mut clients = BTreeSet::new();
    let mut memory = ProcessGpuMemory::default();
    for (index, entry) in entries.flatten().enumerate() {
        if index >= MAX_FDS {
            memory.truncated = true;
            break;
        }
        let Ok(text) = read_text(&entry.path(), MAX_FDINFO) else {
            continue;
        };
        let Some(client) = text
            .lines()
            .find_map(|line| line.strip_prefix("drm-client-id:"))
            .map(str::trim)
        else {
            continue;
        };
        let driver = text
            .lines()
            .find_map(|line| line.strip_prefix("drm-driver:"))
            .map(str::trim)
            .unwrap_or_default();
        if !clients.insert((driver.to_owned(), client.to_owned())) {
            continue;
        }
        for line in text.lines() {
            let Some((region, value)) = line
                .strip_prefix("drm-total-")
                .and_then(|rest| rest.split_once(':'))
            else {
                continue;
            };
            let Some(bytes) = memory_value(value) else {
                continue;
            };
            memory.total = memory.total.saturating_add(bytes);
            if region.starts_with("vram") {
                memory.vram = memory.vram.saturating_add(bytes);
            }
        }
    }
    memory.clients = clients.len();
    Ok(memory)
}

pub(super) fn discrete_vram(roots: &Roots) -> Result<Option<DeviceVram>, SysError> {
    let dir = roots.sys.join("class/drm");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SysError::io(&dir, error)),
    };
    let mut best: Option<DeviceVram> = None;
    for (index, entry) in entries.enumerate() {
        if index >= MAX_DRM_ENTRIES {
            return Err(SysError::Untrusted {
                path: dir,
                reason: "DRM class directory entry budget exceeded",
            });
        }
        let entry = entry.map_err(|e| SysError::io(&dir, e))?;
        let is_card = entry.file_name().to_str().is_some_and(|name| {
            name.strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        if !is_card {
            continue;
        }
        let device = entry.path().join("device");
        let (Some(total), Some(used)) = (
            sysfs_u64(&device.join("mem_info_vram_total"))?,
            sysfs_u64(&device.join("mem_info_vram_used"))?,
        ) else {
            continue;
        };
        if total > 0 && best.is_none_or(|best| total > best.total) {
            best = Some(DeviceVram { total, used });
        }
    }
    Ok(best)
}

/// A decimal sysfs attribute; `None` when the driver does not provide it.
fn sysfs_u64(path: &Path) -> Result<Option<u64>, SysError> {
    let text = match read_text(path, MAX_SYSFS_U64) {
        Ok(text) => text,
        Err(SysError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    text.trim()
        .parse()
        .map(Some)
        .map_err(|_| malformed(path, "decimal sysfs attribute"))
}

fn malformed(path: &Path, reason: &'static str) -> SysError {
    SysError::Untrusted {
        path: path.to_owned(),
        reason,
    }
}

fn kib_field(text: &str, key: &str) -> Option<u64> {
    let line = text.lines().find(|line| line.starts_with(key))?;
    memory_value(&line[key.len()..])
}

/// `N kB` / `N KiB` / `N MiB` / `N GiB` / `N` (bytes).
fn memory_value(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    let scale = match parts.next() {
        None => 1,
        Some("kB" | "KiB") => 1 << 10,
        Some("MiB") => MIB,
        Some("GiB") => GIB,
        Some(_) => return None,
    };
    number.checked_mul(scale)
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
