use super::*;
use std::{
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
};

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // Use the checkout filesystem, never silently substitute a RAM temp dir.
        // `artifacts/` is git-ignored: a fresh worktree does not have it yet.
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts");
        std::fs::create_dir_all(&parent).unwrap();
        let parent = parent.canonicalize().unwrap();
        let root = parent.join(format!(
            "media-snapshot-test-{}-{}",
            std::process::id(),
            NEXT_NAME.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        std::fs::write(
            root.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("scene.json"),
            br#"{"objects":[{"sound":["tone.bin"]}]}"#,
        )
        .unwrap();
        Self { root }
    }

    fn source(&self, bytes: &[u8]) -> OwnedMediaRange {
        std::fs::write(self.root.join("tone.bin"), bytes).unwrap();
        self.load_source()
    }

    fn load_source(&self) -> OwnedMediaRange {
        let mut sounds = wlr_content::load_scene_sounds(&self.root, None).unwrap();
        sounds.remove(0).assets.remove(0).source
    }

    fn batch(&self, lengths: &[u64]) -> MediaSnapshotBatch {
        MediaSnapshotBatch {
            directory: open_spool(&self.root, Path::new("spool")).unwrap(),
            lengths: reserve(lengths, getrlimit(Resource::Fsize).current).unwrap(),
            count: lengths.len(),
            next: Some(0),
        }
    }

    fn empty_spool(&self) {
        assert_eq!(
            std::fs::read_dir(self.root.join("spool")).unwrap().count(),
            0
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[test]
fn reservation_checks_all_lengths_before_payload_work() {
    assert!(reserve(&[SOURCE_BYTES, SOURCE_BYTES], None).is_ok());
    assert!(reserve(&[0; MAX_SOURCES], None).is_ok());
    assert!(reserve(&[SOURCE_BYTES + 1], None).is_err());
    assert!(reserve(&[SOURCE_BYTES, SOURCE_BYTES, 1], None).is_err());
    assert!(reserve(&[1; MAX_SOURCES + 1], None).is_err());
    assert!(reserve(&[u64::MAX], None).is_err());
    assert!(reserve(&[1], Some(0)).is_err());
    assert!(reserve(&[7, 9], Some(8)).is_err());
    assert!(reserve(&[8], Some(8)).is_ok());
    assert!(reserve(&[0], Some(0)).is_ok());
}

#[test]
fn package_snapshot_exposes_only_selected_slice_readonly_at_zero() {
    let fixture = Fixture::new();
    let (batch, mut file) = package_snapshot(&fixture);
    assert_readonly_media_slice(&mut file);
    #[cfg(target_os = "linux")]
    assert_only_readonly_descriptors(&file);
    drop(batch);
    file.seek(SeekFrom::Start(0)).unwrap();
    assert_eq!(file.read(&mut [0; 8]).unwrap(), 5);
}

#[test]
fn named_package_snapshot_exposes_selected_slice_without_proc() {
    #[cfg(target_os = "linux")]
    let _guard = NamedSnapshotWithoutProc::new();

    let fixture = Fixture::new();
    let (_batch, mut file) = package_snapshot(&fixture);
    assert_readonly_media_slice(&mut file);
}

#[cfg(target_os = "linux")]
struct NamedSnapshotWithoutProc {
    previous_force_named: bool,
    previous_proc_unavailable: bool,
}

#[cfg(target_os = "linux")]
impl NamedSnapshotWithoutProc {
    fn new() -> Self {
        Self {
            previous_force_named: FORCE_NAMED_SNAPSHOT.replace(true),
            previous_proc_unavailable: PROC_UNAVAILABLE.replace(true),
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for NamedSnapshotWithoutProc {
    fn drop(&mut self) {
        FORCE_NAMED_SNAPSHOT.set(self.previous_force_named);
        PROC_UNAVAILABLE.set(self.previous_proc_unavailable);
    }
}

fn package_snapshot(fixture: &Fixture) -> (MediaSnapshotBatch, File) {
    let mut package = Vec::new();
    package.extend_from_slice(&8u32.to_le_bytes());
    package.extend_from_slice(b"PKGV0003");
    package.extend_from_slice(&3u32.to_le_bytes());
    for (name, offset, len) in [("before", 0u32, 3u32), ("tone.bin", 3, 5), ("after", 8, 3)] {
        package.extend_from_slice(&u32::try_from(name.len()).unwrap().to_le_bytes());
        package.extend_from_slice(name.as_bytes());
        package.extend_from_slice(&offset.to_le_bytes());
        package.extend_from_slice(&len.to_le_bytes());
    }
    package.extend_from_slice(b"BADaudioEND");
    std::fs::write(fixture.root.join("scene.pkg"), package).unwrap();
    let source = fixture.load_source();
    let mut batch = fixture.batch(&[5]);
    let file = batch.snapshot(&source, &PrepareCancel::new()).unwrap();
    fixture.empty_spool();
    (batch, file)
}

fn assert_readonly_media_slice(file: &mut File) {
    let metadata = file.metadata().unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.len(), 5);
    assert_eq!(metadata.nlink(), 0);
    assert_eq!(file.stream_position().unwrap(), 0);
    assert_eq!(
        rustix::fs::fcntl_getfl(&*file).unwrap() & OFlags::ACCMODE,
        OFlags::RDONLY
    );
    assert!(
        rustix::io::fcntl_getfd(&*file)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"audio");
    assert_eq!(file.read(&mut [0]).unwrap(), 0);
    assert_eq!(file.seek(SeekFrom::Start(1)).unwrap(), 1);
    let mut suffix = [0; 8];
    assert_eq!(file.read(&mut suffix).unwrap(), 4);
    assert_eq!(&suffix[..4], b"udio");
    assert!(file.write(b"x").is_err());
}

#[cfg(target_os = "linux")]
fn assert_only_readonly_descriptors(file: &File) {
    // Every descriptor retained by this helper for the inode must be read-only.
    let identity = file.metadata().unwrap();
    for descriptor in std::fs::read_dir("/proc/self/fd").unwrap() {
        let path = descriptor.unwrap().path();
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.dev() == identity.dev() && metadata.ino() == identity.ino() {
            let fdinfo = std::fs::read_to_string(
                Path::new("/proc/self/fdinfo").join(path.file_name().unwrap()),
            )
            .unwrap();
            let flags = fdinfo
                .lines()
                .find_map(|line| line.strip_prefix("flags:\t"))
                .unwrap();
            assert_eq!(u64::from_str_radix(flags, 8).unwrap() & 3, 0);
        }
    }
}

#[test]
fn exclusive_fallback_unlinks_and_refuses_failed_unlink_with_cleanup() {
    let fixture = Fixture::new();
    let batch = fixture.batch(&[]);
    let mut snapshot = exclusive_unlinked_file(&batch.directory).unwrap();
    let metadata = snapshot.writable_mut().metadata().unwrap();
    assert_eq!(metadata.nlink(), 0);
    assert_eq!(metadata.mode() & 0o777, 0o600);
    fixture.empty_spool();
    let error = exclusive_unlinked_with(&batch.directory, open_readonly_at, |_| Err(Errno::ACCESS))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unlinking media snapshot failed")
    );
    fixture.empty_spool();
}

#[test]
fn exclusive_fallback_refuses_replaced_inode_and_cleans_up() {
    let fixture = Fixture::new();
    let batch = fixture.batch(&[]);
    let replacement = fixture.root.join("replacement");
    std::fs::write(&replacement, b"").unwrap();

    let error = exclusive_unlinked_with(
        &batch.directory,
        |directory, name| {
            std::fs::rename(&replacement, fixture.root.join("spool").join(name))?;
            open_readonly_at(directory, name)
        },
        |_| panic!("the inode check must fail before unlink"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("identity mismatch"));
    fixture.empty_spool();
}

#[test]
fn cancellation_before_copy_and_midcopy_leaves_no_ready_file() {
    let fixture = Fixture::new();
    let source = fixture.source(&vec![42; CHUNK_BYTES + 11]);
    let control = PrepareCancel::new();
    control.cancel();
    let mut batch = fixture.batch(&[source.len()]);
    assert!(batch.snapshot(&source, &control).is_err());
    let error = batch.snapshot(&source, &PrepareCancel::new()).unwrap_err();
    assert!(error.to_string().contains("batch already failed"));
    fixture.empty_spool();
    let control = PrepareCancel::new();
    let mut batch = fixture.batch(&[source.len()]);
    let mut offsets = Vec::new();
    let result = batch.snapshot_inner(&source, &control, |offset| {
        offsets.push(offset);
        control.cancel();
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(offsets, [CHUNK_BYTES as u64]);
    let error = batch.snapshot(&source, &PrepareCancel::new()).unwrap_err();
    assert!(error.to_string().contains("batch already failed"));
    fixture.empty_spool();
}

#[test]
fn exact_chunks_and_failed_batch_cannot_reuse_reservations() {
    let fixture = Fixture::new();
    let source = fixture.source(&vec![42; CHUNK_BYTES + 11]);
    let mut batch = fixture.batch(&[source.len()]);
    let mut offsets = Vec::new();
    let file = batch
        .snapshot_inner(&source, &PrepareCancel::new(), |offset| {
            offsets.push(offset);
            Ok(())
        })
        .unwrap();
    assert_eq!(offsets, [CHUNK_BYTES as u64, CHUNK_BYTES as u64 + 11]);
    assert_eq!(file.metadata().unwrap().len(), source.len());
    assert!(batch.snapshot(&source, &PrepareCancel::new()).is_err());
    let mut batch = fixture.batch(&[source.len(), source.len()]);
    assert!(
        batch
            .snapshot_inner(&source, &PrepareCancel::new(), |_| bail!(
                "injected copy failure"
            ))
            .is_err()
    );
    assert!(batch.snapshot(&source, &PrepareCancel::new()).is_err());
    fixture.empty_spool();
}

#[test]
fn source_change_and_short_underlying_file_refuse_and_cleanup() {
    let fixture = Fixture::new();
    let source = fixture.source(&vec![42; CHUNK_BYTES + 11]);
    let mut batch = fixture.batch(&[source.len()]);
    assert!(
        batch
            .snapshot_inner(&source, &PrepareCancel::new(), |_| {
                std::fs::write(fixture.root.join("tone.bin"), b"short")?;
                Ok(())
            })
            .is_err()
    );
    fixture.empty_spool();
    let mut batch = fixture.batch(&[source.len()]);
    assert!(batch.snapshot(&source, &PrepareCancel::new()).is_err());
    fixture.empty_spool();
}

#[cfg(target_os = "linux")]
#[test]
fn write_failure_returns_error_without_ready_snapshot() {
    let fixture = Fixture::new();
    let source = fixture.source(b"synthetic input");
    let mut full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    assert!(copy_range(&source, &mut full, &PrepareCancel::new(), |_| Ok(())).is_err());
}

#[test]
fn original_deadline_expires_midcopy_and_stays_expired() {
    let fixture = Fixture::new();
    let source = fixture.source(&vec![42; CHUNK_BYTES + 11]);
    let mut batch = fixture.batch(&[source.len()]);
    let budget = std::time::Duration::from_millis(500);
    let control = PrepareCancel::within(budget);
    let error = batch
        .snapshot_inner(&source, &control, |_| {
            std::thread::sleep(budget);
            Ok(())
        })
        .unwrap_err();
    assert!(error.to_string().contains("copying the media file"));
    fixture.empty_spool();
    let mut batch = fixture.batch(&[source.len()]);
    assert!(batch.snapshot(&source, &control).is_err());
    let error = batch.snapshot(&source, &PrepareCancel::new()).unwrap_err();
    assert!(error.to_string().contains("batch already failed"));
    fixture.empty_spool();
}

#[test]
fn spool_refuses_symlinks_and_nonprivate_mode_and_pins_original_inode() {
    let fixture = Fixture::new();
    let path = fixture.root.join("spool");
    let spool = Path::new("spool");
    let directory = open_spool(&fixture.root, spool).unwrap();
    symlink(&path, fixture.root.join("link")).unwrap();
    assert!(open_spool(&fixture.root, Path::new("link")).is_err());
    assert!(open_spool(&fixture.root, Path::new("link/descendant")).is_err());
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    assert!(open_spool(&fixture.root, spool).is_err());
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    std::fs::rename(&path, fixture.root.join("old-spool")).unwrap();
    symlink(fixture.root.join("old-spool"), &path).unwrap();
    let mut snapshot = anonymous_file(&directory).unwrap();
    assert_eq!(snapshot.writable_mut().metadata().unwrap().nlink(), 0);
    assert!(open_spool(&fixture.root, spool).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn tmpfs_spool_is_explicitly_refused_when_host_has_shm() {
    // The Linux test host must provide /dev/shm. Do not silently skip the control.
    let name = format!(
        "wlr-media-snapshot-{}-{}",
        std::process::id(),
        NEXT_NAME.fetch_add(1, Ordering::Relaxed)
    );
    let path = Path::new("/dev/shm").join(&name);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    let result = open_spool(Path::new("/dev/shm"), Path::new(&name));
    std::fs::remove_dir(&path).unwrap();
    assert!(result.unwrap_err().to_string().contains("tmpfs and ramfs"));
}

#[test]
fn inherited_fsize_zero_is_refused_before_snapshot_creation() {
    const CHILD: &str = "WLR_MEDIA_SNAPSHOT_FSIZE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // This branch runs in an exact-owned test subprocess, never the parent.
        rustix::process::setrlimit(
            Resource::Fsize,
            rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        )
        .unwrap();
        assert_eq!(getrlimit(Resource::Fsize).current, Some(0));
        let error = MediaSnapshotBatch::open(&[1], &PrepareCancel::new()).unwrap_err();
        assert!(error.to_string().contains("RLIMIT_FSIZE"));
        return;
    }
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "media_snapshot::tests::inherited_fsize_zero_is_refused_before_snapshot_creation",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "FSIZE child must refuse rather than receive SIGXFSZ: {status}"
    );
}
