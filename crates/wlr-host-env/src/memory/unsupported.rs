//! Memory readings outside Linux: none, fail closed.

use super::{DeviceVram, MemoryPressure, ProcessGpuMemory, ProcessTreeMemory, Roots, SystemMemory};
use crate::SysError;

const WHAT: &str = "memory and GPU memory readings";

pub(super) fn system_memory(_roots: &Roots) -> Result<SystemMemory, SysError> {
    Err(SysError::Unsupported(WHAT))
}

pub(super) fn memory_pressure(_roots: &Roots) -> Result<Option<MemoryPressure>, SysError> {
    Err(SysError::Unsupported(WHAT))
}

pub(super) fn process_tree_memory(
    _roots: &Roots,
    _pid: u32,
) -> Result<ProcessTreeMemory, SysError> {
    Err(SysError::Unsupported(WHAT))
}

pub(super) fn process_gpu_memory(_roots: &Roots, _pid: u32) -> Result<ProcessGpuMemory, SysError> {
    Err(SysError::Unsupported(WHAT))
}

pub(super) fn discrete_vram(_roots: &Roots) -> Result<Option<DeviceVram>, SysError> {
    Err(SysError::Unsupported(WHAT))
}
