//! Readings on fixture `/proc` and `/sys` trees (moved from the manager's
//! `group_fit` tests with the reading code).
use std::fs;
use std::path::PathBuf;

use super::*;

const ROOT: u32 = 100;
const CHILD: u32 = 101;
const GRANDCHILD: u32 = 102;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "wlr-host-env-memory-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("proc")).unwrap();
        fs::create_dir_all(dir.join("sys")).unwrap();
        Self { dir }
    }

    fn roots(&self) -> Roots {
        Roots::at(self.dir.join("proc"), self.dir.join("sys"))
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.dir.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn meminfo(&self, total_mib: u64, available_mib: u64) {
        self.write(
            "proc/meminfo",
            &format!(
                "MemTotal:       {} kB\nMemFree:          1000 kB\nMemAvailable:   {} kB\n",
                total_mib * 1024,
                available_mib * 1024
            ),
        );
    }

    fn pressure(&self, avg10: &str) {
        self.write(
            "proc/pressure/memory",
            &format!(
                "some avg10={avg10} avg60=0.00 avg300=0.00 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
            ),
        );
    }

    fn rollup(&self, pid: u32, mib: u64) {
        self.write(
            &format!("proc/{pid}/smaps_rollup"),
            &format!(
                "00400000-7fff0000 ---p 00000000 00:00 0  [rollup]\nRss:  {} kB\nPss:  {} kB\nPss_Anon: 1 kB\n",
                mib * 2048,
                mib * 1024
            ),
        );
    }

    fn children(&self, pid: u32, task: u32, children: &str) {
        self.write(&format!("proc/{pid}/task/{task}/children"), children);
    }

    /// One DRM client of `ROOT` holding `system_mib` in GTT and `vram_mib` in
    /// VRAM (`drm-total-*`; nothing resident, as idle buffers on an iGPU),
    /// open on two descriptors, next to a non-DRM descriptor.
    fn drm_client(&self, system_mib: u64, vram_mib: u64) {
        let fdinfo = format!(
            "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-total-gtt:\t{} KiB\ndrm-total-vram:\t{} KiB\ndrm-resident-gtt:\t0 KiB\ndrm-resident-vram:\t0 KiB\n",
            system_mib * 1024,
            vram_mib * 1024
        );
        self.write(&format!("proc/{ROOT}/fdinfo/3"), "pos:\t0\nflags:\t02\n");
        self.write(&format!("proc/{ROOT}/fdinfo/9"), &fdinfo);
        self.write(&format!("proc/{ROOT}/fdinfo/10"), &fdinfo);
    }

    fn vram(&self, card: &str, total_mib: u64, used_mib: u64) {
        self.write(
            &format!("sys/class/drm/{card}/device/mem_info_vram_total"),
            &format!("{}\n", total_mib * MIB),
        );
        self.write(
            &format!("sys/class/drm/{card}/device/mem_info_vram_used"),
            &format!("{}\n", used_mib * MIB),
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn is_untrusted<T: std::fmt::Debug>(result: Result<T, SysError>) -> bool {
    matches!(result, Err(SysError::Untrusted { .. }))
}

#[test]
fn reads_system_memory() {
    let fixture = Fixture::new("meminfo");
    fixture.meminfo(32 * 1024, 16 * 1024);
    assert_eq!(
        system_memory(&fixture.roots()).unwrap(),
        SystemMemory {
            total: 32 * GIB,
            available: 16 * GIB,
        }
    );
}

#[test]
fn unreadable_or_incomplete_meminfo_is_an_error() {
    let fixture = Fixture::new("no-meminfo");
    assert!(matches!(
        system_memory(&fixture.roots()),
        Err(SysError::Io { .. })
    ));
    fixture.write("proc/meminfo", "MemTotal: 1000 kB\nMemFree: 10 kB\n");
    assert!(is_untrusted(system_memory(&fixture.roots())));
}

#[test]
fn oversized_meminfo_is_refused() {
    let fixture = Fixture::new("big-meminfo");
    let mut text = "MemTotal: 1000 kB\nMemAvailable: 500 kB\n".to_owned();
    text.push_str(&"X: 0 kB\n".repeat(4096));
    fixture.write("proc/meminfo", &text);
    assert!(is_untrusted(system_memory(&fixture.roots())));
}

#[test]
fn symlinked_meminfo_is_refused() {
    let fixture = Fixture::new("link-meminfo");
    fixture.write("elsewhere", "MemTotal: 1000 kB\nMemAvailable: 500 kB\n");
    std::os::unix::fs::symlink(
        fixture.dir.join("elsewhere"),
        fixture.dir.join("proc/meminfo"),
    )
    .unwrap();
    assert!(system_memory(&fixture.roots()).is_err());
}

#[test]
fn reads_memory_pressure() {
    let fixture = Fixture::new("psi");
    assert_eq!(memory_pressure(&fixture.roots()).unwrap(), None);
    fixture.pressure("10.50");
    assert_eq!(
        memory_pressure(&fixture.roots()).unwrap(),
        Some(MemoryPressure { some_avg10: 10.5 })
    );
    fixture.pressure("NaN");
    assert!(is_untrusted(memory_pressure(&fixture.roots())));
}

#[test]
fn reads_process_tree_pss() {
    let fixture = Fixture::new("tree");
    fixture.rollup(ROOT, 400);
    fixture.rollup(CHILD, 100);
    fixture.rollup(GRANDCHILD, 50);
    fixture.children(ROOT, ROOT, &format!("{CHILD} "));
    // A grandchild through another thread, and a cycle back to the root.
    fixture.children(CHILD, CHILD + 1000, &format!("{GRANDCHILD} {ROOT}"));
    // A listed child that is gone counts as zero.
    fixture.children(GRANDCHILD, GRANDCHILD, "999");
    let tree = process_tree_memory(&fixture.roots(), ROOT).unwrap();
    assert_eq!(
        tree,
        ProcessTreeMemory {
            root_pss: 400 * MIB,
            descendants_pss: 150 * MIB,
            descendants: 3,
            truncated: false,
        }
    );
    assert_eq!(tree.pss(), 550 * MIB);
}

#[test]
fn unreadable_root_pss_is_an_error() {
    let fixture = Fixture::new("no-root");
    fixture.rollup(CHILD, 100);
    fixture.children(ROOT, ROOT, &format!("{CHILD}"));
    assert!(process_tree_memory(&fixture.roots(), ROOT).is_err());
}

#[test]
fn process_tree_is_bounded() {
    let fixture = Fixture::new("wide");
    fixture.rollup(ROOT, 1);
    let children: Vec<String> = (1000..1000 + MAX_TREE_PROCESSES as u32 + 10)
        .map(|pid| pid.to_string())
        .collect();
    fixture.children(ROOT, ROOT, &children.join(" "));
    let tree = process_tree_memory(&fixture.roots(), ROOT).unwrap();
    assert_eq!(tree.descendants, MAX_TREE_PROCESSES);
    assert!(tree.truncated);
}

#[test]
fn reads_gpu_memory_once_per_client() {
    let fixture = Fixture::new("gpu");
    fixture.drm_client(200, 50);
    assert_eq!(
        process_gpu_memory(&fixture.roots(), ROOT).unwrap(),
        ProcessGpuMemory {
            total: 250 * MIB,
            vram: 50 * MIB,
            clients: 1,
            truncated: false,
        }
    );
    // The same client id under another driver is another client.
    fixture.write(
        &format!("proc/{ROOT}/fdinfo/11"),
        "drm-driver:\ti915\ndrm-client-id:\t7\ndrm-total-system0:\t1 MiB\n",
    );
    let memory = process_gpu_memory(&fixture.roots(), ROOT).unwrap();
    assert_eq!((memory.total, memory.clients), (251 * MIB, 2));
}

#[test]
fn gpu_memory_of_a_gone_process_is_an_error() {
    let fixture = Fixture::new("gpu-gone");
    assert!(process_gpu_memory(&fixture.roots(), ROOT).is_err());
}

#[test]
fn reads_the_largest_discrete_vram() {
    let fixture = Fixture::new("vram");
    assert_eq!(discrete_vram(&fixture.roots()).unwrap(), None);
    fs::create_dir_all(fixture.dir.join("sys/class/drm")).unwrap();
    assert_eq!(discrete_vram(&fixture.roots()).unwrap(), None);
    fixture.vram("card1", 8192, 7000);
    fixture.vram("card2", 4096, 0);
    // A connector and a card without VRAM attributes (iGPU) are skipped.
    fixture.vram("card1-DP-1", 65536, 0);
    fs::create_dir_all(fixture.dir.join("sys/class/drm/card0/device")).unwrap();
    let vram = discrete_vram(&fixture.roots()).unwrap().unwrap();
    assert_eq!(
        vram,
        DeviceVram {
            total: 8192 * MIB,
            used: 7000 * MIB,
        }
    );
    assert_eq!(vram.free(), 1192 * MIB);
}

#[test]
fn malformed_vram_attribute_is_an_error() {
    let fixture = Fixture::new("vram-bad");
    fixture.vram("card1", 8192, 0);
    fixture.write("sys/class/drm/card1/device/mem_info_vram_used", "lots\n");
    assert!(is_untrusted(discrete_vram(&fixture.roots())));
}

#[test]
fn memory_values_scale_by_unit() {
    assert_eq!(memory_value(" 3 kB"), Some(3 << 10));
    assert_eq!(memory_value("\t3 KiB"), Some(3 << 10));
    assert_eq!(memory_value("3 MiB"), Some(3 * MIB));
    assert_eq!(memory_value("3 GiB"), Some(3 * GIB));
    assert_eq!(memory_value("3"), Some(3));
    assert_eq!(memory_value("3 TiB"), None);
    assert_eq!(memory_value(&format!("{} GiB", u64::MAX)), None);
}
