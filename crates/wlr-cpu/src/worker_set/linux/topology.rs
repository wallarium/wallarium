//! Hybrid CPU classes from Linux sysfs, restricted to online CPUs.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CpuClass {
    Capacity(u32),
    Fast,
    Efficient,
    LowPower,
    Unknown,
}

#[derive(Debug)]
pub(super) struct Topology {
    /// Class of each online CPU, ordered by CPU ID.
    pub(super) classes: BTreeMap<usize, CpuClass>,
    fastest: CpuClass,
    low_power: Option<CpuClass>,
    explicit_low_power: BTreeSet<usize>,
}

impl Topology {
    /// Read the online CPU classes from the supplied sysfs root.
    pub(super) fn read(root: &Path) -> Option<Self> {
        let cpu = root.join("devices/system/cpu");
        let online = read_cpu_list(&cpu.join("online"))?;
        let devices = root.join("devices");
        let explicit_low_power = read_low_power_cpus(root);
        let capacities = online
            .iter()
            .map(|&id| {
                let value = fs::read_to_string(cpu.join(format!("cpu{id}/cpu_capacity"))).ok()?;
                let capacity = value.trim().parse().ok()?;
                Some((id, CpuClass::Capacity(capacity)))
            })
            .collect::<Option<BTreeMap<_, _>>>();
        if let Some(classes) = capacities {
            let distinct: BTreeSet<_> = classes.values().copied().collect();
            let fastest = *distinct.last()?;
            let low_power = if distinct.len() >= 3 {
                distinct.first().copied()
            } else {
                None
            };
            return (distinct.len() >= 2).then_some(Self {
                classes,
                fastest,
                low_power,
                explicit_low_power,
            });
        }

        // The named masks also work on kernels without a complete capacity table.
        let fast = read_cpu_list(&devices.join("cpu_core/cpus")).unwrap_or_default();
        let efficient = read_cpu_list(&devices.join("cpu_atom/cpus")).unwrap_or_default();
        let classes: BTreeMap<_, _> = online
            .into_iter()
            .map(|id| {
                let class = if explicit_low_power.contains(&id) {
                    CpuClass::LowPower
                } else if fast.contains(&id) {
                    CpuClass::Fast
                } else if efficient.contains(&id) {
                    CpuClass::Efficient
                } else {
                    CpuClass::Unknown
                };
                (id, class)
            })
            .collect();
        let distinct: BTreeSet<_> = classes
            .values()
            .copied()
            .filter(|&class| class != CpuClass::Unknown)
            .collect();
        (distinct.len() >= 2).then_some(Self {
            classes,
            fastest: CpuClass::Fast,
            low_power: Some(CpuClass::LowPower),
            explicit_low_power,
        })
    }

    /// Online CPUs in the fastest class outside the explicit low-power mask.
    pub(super) fn fast(&self) -> Vec<usize> {
        self.classes
            .iter()
            .filter_map(|(&id, &class)| {
                (class == self.fastest && !self.explicit_low_power.contains(&id)).then_some(id)
            })
            .collect()
    }

    /// All online CPUs except those identified as low power.
    pub(super) fn no_low_power(&self) -> Vec<usize> {
        self.classes
            .iter()
            .filter_map(|(&id, &class)| {
                (Some(class) != self.low_power && !self.explicit_low_power.contains(&id))
                    .then_some(id)
            })
            .collect()
    }
}

pub(super) fn read_low_power_cpus(root: &Path) -> BTreeSet<usize> {
    read_cpu_list(&root.join("devices/cpu_lowpower/cpus")).unwrap_or_default()
}

fn read_cpu_list(path: &Path) -> Option<BTreeSet<usize>> {
    let text = fs::read_to_string(path).ok()?;
    let mut cpus = BTreeSet::new();
    let text = text.trim();
    if text.is_empty() {
        return Some(cpus);
    }
    for entry in text.split(',') {
        let (first, last) = entry.split_once('-').unwrap_or((entry, entry));
        let first = first.parse::<usize>().ok()?;
        let last = last.parse::<usize>().ok()?;
        if first > last {
            return None;
        }
        cpus.extend(first..=last);
    }
    Some(cpus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct Sysfs(PathBuf);

    impl Sysfs {
        fn new(online: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = loop {
                let dir = std::env::temp_dir().join(format!(
                    "wlr-particle-topology-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&dir) {
                    Ok(()) => break dir,
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => panic!("could not create {dir:?}: {err}"),
                }
            };
            let sysfs = Self(dir);
            sysfs.write("devices/system/cpu/online", online);
            sysfs
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn capacities(&self, groups: &[(usize, u32)]) {
            let mut cpu = 0;
            for &(count, capacity) in groups {
                for _ in 0..count {
                    self.write(
                        &format!("devices/system/cpu/cpu{cpu}/cpu_capacity"),
                        &format!("{capacity}\n"),
                    );
                    cpu += 1;
                }
            }
        }

        fn named_classes(&self) {
            self.write("devices/cpu_core/cpus", "0-5\n");
            self.write("devices/cpu_atom/cpus", "6-15\n");
            self.write("devices/cpu_lowpower/cpus", "14-15\n");
        }

        fn topology(&self) -> Option<Topology> {
            Topology::read(&self.0)
        }
    }

    impl Drop for Sysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn three_capacities_exclude_only_the_lowest_class() {
        use super::super::{Affinity, CpuSet, worker_cpus_in};
        use crate::worker_set::worker_thread_count;

        let sysfs = Sysfs::new("0-15\n");
        sysfs.capacities(&[(6, 1024), (8, 741), (2, 294)]);
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.fast(), (0..6).collect::<Vec<_>>());
        assert_eq!(topology.classes[&0], CpuClass::Capacity(1024));
        assert_eq!(topology.classes[&6], CpuClass::Capacity(741));
        assert_eq!(topology.classes[&14], CpuClass::Capacity(294));

        let mut inherited = CpuSet::new();
        for cpu in 0..16 {
            inherited.set(cpu);
        }
        let cpus = worker_cpus_in(Affinity::NoLowPower, &sysfs.0, &inherited).unwrap();
        assert_eq!(cpus, (0..14).collect::<Vec<_>>());
        assert_eq!(worker_thread_count(5, 16, cpus.len()), 5);
    }

    #[test]
    fn two_capacities_keep_both_classes_for_no_low_power() {
        let sysfs = Sysfs::new("0-13");
        sysfs.capacities(&[(6, 1024), (8, 741)]);
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.fast(), (0..6).collect::<Vec<_>>());
        assert_eq!(topology.no_low_power(), (0..14).collect::<Vec<_>>());
    }

    #[test]
    fn explicit_low_power_mask_excludes_lpe_with_e_cores_offline() {
        let sysfs = Sysfs::new("0-5,14-15");
        sysfs.capacities(&[(6, 1024), (8, 741), (2, 294)]);
        sysfs.write("devices/cpu_lowpower/cpus", "14-15\n");
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.no_low_power(), [0, 1, 2, 3, 4, 5]);
        assert_eq!(topology.fast(), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn both_online_capacities_qualify_for_no_low_power_without_explicit_mask() {
        let sysfs = Sysfs::new("0-5,14-15");
        sysfs.capacities(&[(6, 1024), (8, 741), (2, 294)]);
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.no_low_power(), [0, 1, 2, 3, 4, 5, 14, 15]);
        assert_eq!(topology.fast(), [0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn explicit_low_power_mask_also_excludes_cpus_in_the_fastest_class() {
        let sysfs = Sysfs::new("0-4");
        sysfs.capacities(&[(2, 1024), (2, 741), (1, 294)]);
        sysfs.write("devices/cpu_lowpower/cpus", "1\n");
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.no_low_power(), [0, 2, 3]);
        assert_eq!(topology.fast(), [0]);
    }

    #[test]
    fn uniform_capacities_are_not_hybrid() {
        let sysfs = Sysfs::new("0-15");
        sysfs.capacities(&[(16, 1024)]);
        sysfs.named_classes();
        assert!(sysfs.topology().is_none());
    }

    #[test]
    fn worker_policies_honor_explicit_low_power_without_hybrid_classes() {
        use super::super::{Affinity, CpuSet, worker_cpus_in};

        let mut inherited = CpuSet::new();
        for cpu in 0..16 {
            inherited.set(cpu);
        }
        for capacity_count in [0, 15, 16] {
            let sysfs = Sysfs::new("0-15");
            sysfs.capacities(&[(capacity_count, 1024)]);
            for policy in [Affinity::NoLowPower, Affinity::FastOnly] {
                assert_eq!(worker_cpus_in(policy, &sysfs.0, &inherited), None);
            }
            sysfs.write("devices/cpu_lowpower/cpus", "14-15\n");
            for policy in [Affinity::NoLowPower, Affinity::FastOnly] {
                assert_eq!(
                    worker_cpus_in(policy, &sysfs.0, &inherited),
                    Some((0..14).collect()),
                    "{policy:?}, {capacity_count} capacity files"
                );
            }
            assert_eq!(worker_cpus_in(Affinity::None, &sysfs.0, &inherited), None);
        }
    }

    #[test]
    fn fast_workers_exclude_explicit_low_power_when_fast_cpus_are_unavailable() {
        use super::super::{Affinity, CpuSet, worker_cpus_in};

        let sysfs = Sysfs::new("0-15");
        sysfs.named_classes();
        let mut inherited = CpuSet::new();
        inherited.set(8);
        inherited.set(14);
        assert_eq!(
            worker_cpus_in(Affinity::FastOnly, &sysfs.0, &inherited),
            Some(vec![8])
        );
    }

    #[test]
    fn missing_capacities_fall_back_to_named_classes() {
        let sysfs = Sysfs::new("0-15");
        sysfs.named_classes();
        let topology = sysfs.topology().unwrap();
        assert_eq!(topology.fast(), (0..6).collect::<Vec<_>>());
        assert_eq!(topology.no_low_power(), (0..14).collect::<Vec<_>>());
        assert_eq!(topology.classes[&0], CpuClass::Fast);
        assert_eq!(topology.classes[&6], CpuClass::Efficient);
        assert_eq!(topology.classes[&14], CpuClass::LowPower);
    }

    #[test]
    fn capacities_and_named_classes_both_exclude_offline_cpus() {
        let capacities = Sysfs::new("0-4,7,9,14\n");
        capacities.capacities(&[(6, 1024), (8, 741), (2, 294)]);
        let named = Sysfs::new("0-4,7,9,14\n");
        named.named_classes();
        for sysfs in [&capacities, &named] {
            let topology = sysfs.topology().unwrap();
            assert_eq!(topology.fast(), [0, 1, 2, 3, 4]);
            assert_eq!(topology.no_low_power(), [0, 1, 2, 3, 4, 7, 9]);
            assert_eq!(
                topology.classes.keys().copied().collect::<Vec<_>>(),
                [0, 1, 2, 3, 4, 7, 9, 14]
            );
        }
    }

    #[test]
    fn absent_topology_leaves_affinity_unconfigured() {
        let sysfs = Sysfs::new("0-3");
        assert!(sysfs.topology().is_none());
    }
}
