//! Candidate fit policy on fixture `/proc` and `/sys` trees (decision
//! `shared/group-candidate-fit`). Parsing of the readings is tested with the
//! adapter in `wlr-host-env` (`memory/linux_tests.rs`); these tests pin what
//! each reading, failed reading or truncated reading means for the switch.
use std::path::PathBuf;

use super::*;
use wlr_platform::SurfaceSize;

const ROOT: u32 = 100;
const CHILD: u32 = 101;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "wlr-group-fit-{name}-{}-{:?}",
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

    fn remove(&self, relative: &str) {
        let path = self.dir.join(relative);
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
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

    /// Root `ROOT` with one child `CHILD`, PSS in MiB, and one DRM client of
    /// the root holding `system_mib` in system memory and `vram_mib` in VRAM
    /// (`drm-total-*`; nothing resident, as idle buffers on an iGPU).
    fn generation(&self, root_pss: u64, child_pss: u64, system_mib: u64, vram_mib: u64) {
        let rollup = |mib: u64| {
            format!(
                "00400000-7fff0000 ---p 00000000 00:00 0  [rollup]\nRss:  {} kB\nPss:  {} kB\nPss_Anon: 1 kB\n",
                mib * 2048,
                mib * 1024
            )
        };
        self.write(&format!("proc/{ROOT}/smaps_rollup"), &rollup(root_pss));
        self.write(
            &format!("proc/{ROOT}/task/{ROOT}/children"),
            &format!("{CHILD} "),
        );
        self.write(&format!("proc/{CHILD}/smaps_rollup"), &rollup(child_pss));
        let fdinfo = format!(
            "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t7\ndrm-total-gtt:\t{} KiB\ndrm-total-vram:\t{} KiB\ndrm-resident-gtt:\t0 KiB\ndrm-resident-vram:\t0 KiB\n",
            system_mib * 1024,
            vram_mib * 1024
        );
        self.write(&format!("proc/{ROOT}/fdinfo/3"), "pos:\t0\nflags:\t02\n");
        self.write(&format!("proc/{ROOT}/fdinfo/9"), &fdinfo);
        // A second descriptor of the same DRM client counts once.
        self.write(&format!("proc/{ROOT}/fdinfo/10"), &fdinfo);
    }

    fn vram(&self, total_mib: u64, used_mib: u64) {
        self.write(
            "sys/class/drm/card1/device/mem_info_vram_total",
            &format!("{}\n", total_mib * MIB),
        );
        self.write(
            "sys/class/drm/card1/device/mem_info_vram_used",
            &format!("{}\n", used_mib * MIB),
        );
        fs::create_dir_all(self.dir.join("sys/class/drm/card1-DP-1")).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn is_exceeds(fit: &CandidateFit) -> bool {
    matches!(fit, CandidateFit::Exceeds { .. })
}

#[test]
fn running_weight_sums_the_tree_and_its_gpu_memory() {
    let fixture = Fixture::new("weight");
    fixture.generation(400, 100, 200, 50);
    let fact = running_fact(&fixture.roots(), ROOT);
    // PSS of root and child plus the DRM client counted once.
    assert_eq!(
        fact,
        Fact {
            known: Need {
                bytes: (400 + 100 + 200 + 50) * MIB,
                gpu: 50 * MIB,
            },
            complete: true,
        }
    );
}

#[test]
fn same_project_fits_with_room() {
    let fixture = Fixture::new("same-fits");
    fixture.meminfo(32 * 1024, 16 * 1024);
    fixture.pressure("0.00");
    fixture.generation(400, 100, 200, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn same_project_exceeds_without_room() {
    let fixture = Fixture::new("same-exceeds");
    // need 1500 MiB ×1.25 = 1875 + reserve 5 % of 32 GiB (1638) = 3513 > 3000.
    fixture.meminfo(32 * 1024, 3000);
    fixture.generation(1000, 300, 200, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
    // The same weight fits once the headroom is there: 3513 ≤ 3600.
    fixture.meminfo(32 * 1024, 3600);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

/// Memory a Shared launch frees first (the spare display process) counts as
/// available: 3000 MiB available plus 600 MiB released fits as 3600 does.
#[test]
fn released_memory_counts_as_available() {
    let fixture = Fixture::new("released");
    fixture.meminfo(32 * 1024, 3000);
    fixture.generation(1000, 300, 200, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
    let fit = assess(
        &fixture.roots(),
        Some(ROOT),
        &Candidate::SameProject,
        600 * MIB,
    );
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn reserve_is_at_least_one_gib() {
    let small = SystemMemory {
        total: 8 * GIB,
        available: 0,
    };
    assert_eq!(reserve(small), GIB);
    let large = SystemMemory {
        total: 64 * GIB,
        available: 0,
    };
    assert_eq!(reserve(large), 64 * GIB / 20);
}

#[test]
fn memory_pressure_exceeds() {
    let fixture = Fixture::new("psi");
    fixture.meminfo(32 * 1024, 30 * 1024);
    fixture.generation(100, 0, 0, 0);
    fixture.pressure("10.50");
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
    fixture.pressure("10.00");
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn unreadable_meminfo_exceeds() {
    let fixture = Fixture::new("no-meminfo");
    fixture.generation(100, 0, 0, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn no_vram_source_does_not_block() {
    let fixture = Fixture::new("no-vram");
    fixture.meminfo(64 * 1024, 48 * 1024);
    fixture.generation(100, 0, 0, 20 * 1024);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn discrete_vram_short_exceeds() {
    let fixture = Fixture::new("vram");
    fixture.meminfo(64 * 1024, 48 * 1024);
    fixture.generation(100, 0, 0, 1000);
    // 1000 MiB ×1.25 = 1250 > 8192 − 7000 = 1192.
    fixture.vram(8192, 7000);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
    fixture.vram(8192, 6000);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn other_project_follows_the_formula() {
    let shape = ProjectShape {
        members: vec![[2560, 1440], [1920, 1080]],
        content: Content::Scene {
            textures: vec![[2048, 2048], [1024, 512]],
            scripts: false,
        },
    };
    // Each texture rounds down on its own.
    let textures = 2048 * 2048 * 4 * 4 / 3 + 1024 * 512 * 4 * 4 / 3;
    let targets = (2560 * 1440 + 1920 * 1080) * 8 * 7;
    assert_eq!(
        shape_need(&shape),
        Need {
            bytes: 105 * MIB + textures + targets,
            gpu: textures + targets,
        }
    );
}

/// A candidate scene with live SceneScript brings its own script worker:
/// make-before-break runs two of them, the running one in the fact and the
/// candidate's in its shape (decision `shared/live-scenescript-in-shared`).
#[test]
fn a_scripted_candidate_counts_its_script_worker() {
    let plain = ProjectShape {
        members: vec![[1920, 1080], [1920, 1080]],
        content: Content::Scene {
            textures: vec![[1024, 1024]],
            scripts: false,
        },
    };
    let scripted = ProjectShape {
        content: Content::Scene {
            textures: vec![[1024, 1024]],
            scripts: true,
        },
        ..plain.clone()
    };
    let (plain_need, scripted_need) = (shape_need(&plain), shape_need(&scripted));
    assert_eq!(scripted_need.bytes, plain_need.bytes + SCRIPT_WORKER_BYTES);
    assert_eq!(
        scripted_need.gpu, plain_need.gpu,
        "the worker is CPU memory"
    );
    // Just enough memory for the plain candidate is too little with scripts.
    let fixture = Fixture::new("scripted-shape");
    fixture.generation(100, 0, 0, 0);
    let wanted = |need: Need| (need.bytes + need.bytes / 4 + GIB).div_ceil(MIB);
    fixture.meminfo(16 * 1024, wanted(plain_need));
    let fit = assess(
        &fixture.roots(),
        Some(ROOT),
        &Candidate::Other(Some(plain)),
        0,
    );
    assert_eq!(fit, CandidateFit::Fits);
    let fit = assess(
        &fixture.roots(),
        Some(ROOT),
        &Candidate::Other(Some(scripted)),
        0,
    );
    assert!(is_exceeds(&fit), "{fit:?}");
}

fn surface(physical: [u32; 2], scale120: u32) -> SurfaceSize {
    SurfaceSize {
        physical: wlr_platform::PhysicalSize {
            width: physical[0],
            height: physical[1],
        },
        css_size: physical.map(|side| side * 120 / scale120),
        scale120,
    }
}

/// One browser for the generation and a view for each distinct viewport of
/// its members (decision `shared/web-groups`, «Память кандидата»): two
/// outputs of one size and scale share a view, another scale opens one more.
#[test]
fn web_shape_counts_one_instance_and_a_view_per_distinct_viewport() {
    let same = ProjectShape::web(&[surface([2560, 1440], 120), surface([2560, 1440], 120)]);
    assert_eq!(same.content, Content::Web { views: 1 });
    assert_eq!(same.members, vec![[2560, 1440], [2560, 1440]]);
    let targets = 2 * 2560 * 1440 * 8 * 7;
    assert_eq!(
        shape_need(&same),
        Need {
            bytes: 640 * MIB + targets,
            gpu: targets,
        }
    );
    // The same physical extent at another scale is another page viewport.
    let scaled = ProjectShape::web(&[surface([2560, 1440], 120), surface([2560, 1440], 150)]);
    assert_eq!(scaled.content, Content::Web { views: 2 });
    assert_eq!(
        shape_need(&scaled),
        Need {
            bytes: 640 * MIB + 128 * MIB + targets,
            gpu: targets,
        }
    );
    let different = ProjectShape::web(&[
        surface([2880, 1800], 150),
        surface([2560, 1440], 120),
        surface([2560, 1440], 120),
    ]);
    assert_eq!(different.content, Content::Web { views: 2 });
    assert_eq!(
        shape_need(&different).bytes,
        640 * MIB + 128 * MIB + (2880 * 1800 + 2 * 2560 * 1440) * 8 * 7
    );
}

#[test]
fn other_project_exceeds_by_its_shape() {
    let fixture = Fixture::new("other-shape");
    // The running generation is small; the candidate's own weight decides.
    fixture.meminfo(16 * 1024, 2500);
    fixture.generation(100, 0, 0, 0);
    let shape = ProjectShape {
        members: vec![[3840, 2160]],
        content: Content::Scene {
            textures: vec![[4096, 4096]; 8],
            scripts: false,
        },
    };
    let fit = assess(
        &fixture.roots(),
        Some(ROOT),
        &Candidate::Other(Some(shape)),
        0,
    );
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn unknown_other_project_weighs_at_least_the_floor() {
    let fixture = Fixture::new("other-unknown");
    fixture.generation(100, 0, 0, 0);
    // 1 GiB ×1.25 = 1280 + reserve 1024 = 2304.
    fixture.meminfo(8 * 1024, 2200);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::Other(None), 0);
    assert!(is_exceeds(&fit), "{fit:?}");
    fixture.meminfo(8 * 1024, 2400);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::Other(None), 0);
    assert_eq!(fit, CandidateFit::Fits);
    // A heavier running generation raises the fallback to its own weight:
    // 2000 ×1.25 + 1024 = 3524 > 2400.
    fixture.generation(2000, 0, 0, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::Other(None), 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn monitor_reads_at_most_once_per_second() {
    let fixture = Fixture::new("monitor");
    fixture.meminfo(16 * 1024, 8 * 1024);
    let mut monitor = FitMonitor::new(fixture.roots());
    let start = Instant::now();
    assert!(monitor.memory_ok(start));
    // Below the 1 GiB reserve, but within the interval nothing is read.
    fixture.meminfo(16 * 1024, 512);
    assert!(monitor.memory_ok(start + Duration::from_millis(500)));
    assert!(monitor.memory_ok(start + Duration::from_millis(999)));
    assert!(!monitor.memory_ok(start + POLL_INTERVAL));
    // Back above the reserve: the next read after the interval sees it.
    fixture.meminfo(16 * 1024, 4096);
    assert!(!monitor.memory_ok(start + Duration::from_millis(1500)));
    assert!(monitor.memory_ok(start + Duration::from_millis(2000)));
}

#[test]
fn no_psi_does_not_block() {
    let fixture = Fixture::new("psi-none");
    fixture.meminfo(32 * 1024, 30 * 1024);
    fixture.generation(100, 0, 0, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits);
}

#[test]
fn malformed_pressure_exceeds() {
    let fixture = Fixture::new("psi-bad");
    fixture.meminfo(32 * 1024, 30 * 1024);
    fixture.generation(100, 0, 0, 0);
    fixture.write("proc/pressure/memory", "some avg10=garbage\n");
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn malformed_vram_exceeds() {
    let fixture = Fixture::new("vram-bad");
    fixture.meminfo(64 * 1024, 48 * 1024);
    fixture.generation(100, 0, 0, 0);
    fixture.vram(8192, 0);
    fixture.write("sys/class/drm/card1/device/mem_info_vram_used", "garbage\n");
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

/// Memory where a 100 MiB generation fits but the 1 GiB floor does not:
/// 1 GiB ×1.25 = 1280 + reserve 1024 = 2304 > 2200 ≥ 100 ×1.25 + 1024.
fn floor_fixture(name: &str) -> Fixture {
    let fixture = Fixture::new(name);
    fixture.meminfo(8 * 1024, 2200);
    fixture.generation(100, 0, 0, 0);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert_eq!(fit, CandidateFit::Fits, "the known weight alone fits");
    fixture
}

#[test]
fn unreadable_gpu_memory_weighs_at_least_the_floor() {
    let fixture = floor_fixture("gpu-unreadable");
    fixture.remove(&format!("proc/{ROOT}/fdinfo"));
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn truncated_process_tree_weighs_at_least_the_floor() {
    let fixture = floor_fixture("tree-truncated");
    let children: String = (1000..1257).map(|pid| format!("{pid} ")).collect();
    fixture.write(&format!("proc/{ROOT}/task/{ROOT}/children"), &children);
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn truncated_gpu_memory_weighs_at_least_the_floor() {
    let fixture = floor_fixture("gpu-truncated");
    for fd in 100..4200 {
        fixture.write(&format!("proc/{ROOT}/fdinfo/{fd}"), "pos:\t0\n");
    }
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn unreadable_tree_keeps_the_known_gpu_part() {
    let fixture = Fixture::new("tree-unreadable");
    // GPU 2000 MiB ×1.25 = 2500 + reserve 1024 = 3524 > 3000; the floor
    // alone (2304) would fit.
    fixture.meminfo(8 * 1024, 3000);
    fixture.generation(100, 0, 2000, 0);
    fixture.remove(&format!("proc/{ROOT}/smaps_rollup"));
    let fit = assess(&fixture.roots(), Some(ROOT), &Candidate::SameProject, 0);
    assert!(is_exceeds(&fit), "{fit:?}");
}

#[test]
fn monitor_keeps_the_candidate_on_unreadable_meminfo() {
    let fixture = Fixture::new("monitor-unreadable");
    let mut monitor = FitMonitor::new(fixture.roots());
    let start = Instant::now();
    assert!(monitor.memory_ok(start));
    fixture.meminfo(16 * 1024, 8 * 1024);
    assert!(monitor.memory_ok(start + POLL_INTERVAL));
    fixture.write("proc/meminfo", "garbage\n");
    assert!(monitor.memory_ok(start + POLL_INTERVAL * 2));
}

#[test]
fn tex_storage_reads_large_r8_header() {
    let fixture = Fixture::new("large-r8");
    let path = fixture.dir.join("mask.tex");
    let mut header = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [9u32, 2, 8192, 4608, 8192, 4608, 0] {
        header.extend_from_slice(&word.to_le_bytes());
    }
    fs::write(&path, &header).unwrap();
    assert_eq!(tex_storage(&path), Some([8192, 4608]));
}

#[test]
fn loose_textures_read_storage_extents() {
    let fixture = Fixture::new("tex");
    let project = fixture.dir.join("project");
    let mut header = b"TEXV0005\0TEXI0001\0".to_vec();
    for word in [0u32, 0, 2048, 1024, 1920, 1000, 0] {
        header.extend_from_slice(&word.to_le_bytes());
    }
    fs::create_dir_all(project.join("materials/sub")).unwrap();
    fs::write(project.join("materials/sub/a.tex"), &header).unwrap();
    fs::write(project.join("materials/b.json"), b"{}").unwrap();
    assert_eq!(loose_textures(&project), Some(vec![[2048, 1024]]));
    fs::write(project.join("materials/bad.tex"), b"TEXV0004").unwrap();
    assert_eq!(loose_textures(&project), None);
    fs::remove_file(project.join("materials/bad.tex")).unwrap();
    fs::write(project.join("scene.pkg"), b"").unwrap();
    assert_eq!(loose_textures(&project), None);
    fs::remove_file(project.join("scene.pkg")).unwrap();
    fs::write(project.join("gifscene.pkg"), b"").unwrap();
    assert_eq!(loose_textures(&project), None);
}
