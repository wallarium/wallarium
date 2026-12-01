//! Trusted caller policy for retained Scene CPU pixels, not RSS or GPU memory.
use crate::{ContentError, invalid};

/// Default retained CPU-pixel budget of one scene, MiB (decision `scene/cpu-pixel-decode-budget`).
///
/// Real 4K Workshop scenes (several 3840x2160 layers plus tens of 1920x1080
/// RGBA effect masks) retain 340–400 MiB; 256 refused them. The budget guards
/// against pathological content, not against ordinary 4K scenes.
pub const SCENE_CPU_DEFAULT_MIB: u64 = 512;
/// Hard ceiling of a trusted explicit request, MiB.
pub const SCENE_CPU_MAX_MIB: u64 = 1024;

/// Validated, immutable per-preparation retained CPU pixel budget.
/// Authored content cannot construct or raise this policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneCpuBudget(usize);
impl SceneCpuBudget {
    /// Accept a trusted integer MiB request within the hard
    /// 1..=[`SCENE_CPU_MAX_MIB`] policy.
    ///
    /// # Errors
    /// Rejects zero, values above the ceiling and byte-conversion overflow before asset reads.
    pub fn from_mib(mib: u64) -> Result<Self, ContentError> {
        if !(1..=SCENE_CPU_MAX_MIB).contains(&mib) {
            return Err(invalid(
                "scene CPU budget",
                format!("trusted scene decoded MiB must be 1..{SCENE_CPU_MAX_MIB}"),
            ));
        }
        let bytes = usize::try_from(mib)
            .ok()
            .and_then(|n| n.checked_mul(1 << 20))
            .ok_or_else(|| {
                invalid(
                    "scene CPU budget",
                    "scene decoded MiB byte conversion overflow",
                )
            })?;
        Ok(Self(bytes))
    }
    /// Actual retained CPU-pixel ceiling. Other resource limits remain independent.
    pub fn bytes(self) -> usize {
        self.0
    }
}
impl Default for SceneCpuBudget {
    fn default() -> Self {
        Self::from_mib(SCENE_CPU_DEFAULT_MIB).expect("default lies within the hard policy")
    }
}
