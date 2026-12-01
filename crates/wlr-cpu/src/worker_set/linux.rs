use std::{io::Write as _, path::Path, sync::Once};

use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

use super::Affinity;

#[path = "linux/topology.rs"]
mod topology;

pub(super) fn worker_cpus(policy: Affinity) -> Option<Vec<usize>> {
    let inherited = sched_getaffinity(None).ok()?;
    worker_cpus_in(policy, Path::new("/sys"), &inherited)
}

fn worker_cpus_in(policy: Affinity, sysfs: &Path, inherited: &CpuSet) -> Option<Vec<usize>> {
    if policy == Affinity::None {
        return None;
    }
    let policy_cpus = affinity_cpus(policy, sysfs);
    intersect_affinity(policy_cpus, inherited).or_else(|| {
        // An explicit mask is authoritative even when no hybrid classes were
        // found or the selected class is absent from the inherited mask.
        let low_power = topology::read_low_power_cpus(sysfs);
        if !low_power
            .iter()
            .any(|&cpu| cpu < CpuSet::MAX_CPU && inherited.is_set(cpu))
        {
            return None;
        }
        let eligible: Vec<_> = (0..CpuSet::MAX_CPU)
            .filter(|cpu| inherited.is_set(*cpu) && !low_power.contains(cpu))
            .collect();
        (!eligible.is_empty()).then_some(eligible)
    })
}

fn affinity_cpus(policy: Affinity, sysfs: &Path) -> Vec<usize> {
    let Some(topology) = topology::Topology::read(sysfs) else {
        return Vec::new();
    };
    match policy {
        Affinity::None => Vec::new(),
        Affinity::NoLowPower => topology.no_low_power(),
        Affinity::FastOnly => topology.fast(),
    }
}

fn intersect_affinity(mut policy_cpus: Vec<usize>, inherited: &CpuSet) -> Option<Vec<usize>> {
    policy_cpus.retain(|&cpu| cpu < CpuSet::MAX_CPU && inherited.is_set(cpu));
    (!policy_cpus.is_empty()).then_some(policy_cpus)
}

fn pin_mask(selected: &[usize], current: &CpuSet) -> Option<CpuSet> {
    let mut mask = CpuSet::new();
    for &cpu in selected {
        if cpu < CpuSet::MAX_CPU && current.is_set(cpu) {
            mask.set(cpu);
        }
    }
    (mask.count() != 0).then_some(mask)
}

fn pin_selected_cpus(cpus: &[usize], current: &CpuSet) -> rustix::io::Result<()> {
    let Some(mask) = pin_mask(cpus, current) else {
        return Ok(());
    };
    sched_setaffinity(None, &mask)
}

pub(super) fn pin_current_thread(cpus: &[usize]) {
    static AFFINITY_WARNING: Once = Once::new();
    let result = sched_getaffinity(None).and_then(|current| pin_selected_cpus(cpus, &current));
    if let Err(error) = result {
        AFFINITY_WARNING.call_once(|| {
            let _ = writeln!(std::io::stderr(), "worker kept current affinity: {error}");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::{WorkerSet, worker_thread_count};
    use super::*;

    #[test]
    fn inherited_affinity_limits_the_worker_mask_and_count() {
        let policy: Vec<_> = (0..14).collect();
        for (inherited, expected, threads) in [
            (vec![14, 15, 16], None, 2),
            (vec![2], Some(vec![2]), 1),
            (vec![2, 3], Some(vec![2, 3]), 2),
            ((0..16).collect(), Some(policy.clone()), 4),
        ] {
            let mut mask = CpuSet::new();
            for &cpu in &inherited {
                mask.set(cpu);
            }
            let effective = intersect_affinity(policy.clone(), &mask);
            assert_eq!(effective, expected, "inherited CPUs {inherited:?}");
            assert_eq!(
                worker_thread_count(4, inherited.len(), effective.as_ref().map_or(0, Vec::len)),
                threads,
                "inherited CPUs {inherited:?}"
            );
        }
    }

    #[test]
    fn pin_mask_intersects_selected_cpus_with_current_affinity() {
        let selected: Vec<_> = (0..14).collect();
        let mut current = CpuSet::new();
        current.set(2);
        assert_eq!(pin_mask(&selected, &current), Some(current));

        current.clear();
        current.set(14);
        assert_eq!(pin_mask(&selected, &current), None);

        for cpu in 0..16 {
            current.set(cpu);
        }
        let mut expected = current;
        expected.unset(14);
        expected.unset(15);
        assert_eq!(pin_mask(&selected, &current), Some(expected));
    }

    #[test]
    fn pinning_with_no_selected_cpus_in_the_current_mask_succeeds() {
        let mut current = CpuSet::new();
        current.set(2);
        assert_eq!(pin_selected_cpus(&[3], &current), Ok(()));
    }

    #[test]
    fn pinning_a_worker_keeps_its_narrower_affinity() {
        std::thread::spawn(|| {
            let inherited = sched_getaffinity(None).unwrap();
            let cpus: Vec<_> = (0..CpuSet::MAX_CPU)
                .filter(|&cpu| inherited.is_set(cpu))
                .take(2)
                .collect();
            let &[first, second] = cpus.as_slice() else {
                return; // A single-CPU environment cannot exercise widening.
            };
            let mut narrow = CpuSet::new();
            narrow.set(first);
            sched_setaffinity(None, &narrow).unwrap();

            for cpus in [vec![first, second], vec![second]] {
                WorkerSet {
                    threads: 1,
                    cpus: Some(cpus),
                }
                .pin_current_thread();
                assert_eq!(sched_getaffinity(None).unwrap(), narrow);
            }
        })
        .join()
        .unwrap();
    }
}
