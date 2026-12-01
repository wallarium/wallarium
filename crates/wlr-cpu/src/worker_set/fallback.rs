use super::Affinity;

pub(super) fn worker_cpus(_policy: Affinity) -> Option<Vec<usize>> {
    None
}

pub(super) fn pin_current_thread(_cpus: &[usize]) {}
