//! The build of a browser runtime, read from hand-made libraries.
use super::*;
use std::fs;

/// The answer for a runtime directory whose `libcef.so` has these bytes.
fn check(name: &str, bytes: &[u8]) -> std::io::Result<bool> {
    let root = std::env::temp_dir().join(format!("wlr-cef-build-{}-{name}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("libcef.so"), bytes).unwrap();
    let result = is_expected(&root);
    fs::remove_dir_all(&root).unwrap();
    result
}

#[test]
fn only_the_expected_build_is_accepted() {
    assert!(check("expected", &fixture_library(true)).unwrap());
    assert!(!check("another", &fixture_library(false)).unwrap());
}

#[test]
fn damaged_and_foreign_files_are_another_build_and_never_panic() {
    let library = fixture_library(true);
    for length in 0..library.len() {
        assert!(!check("cut", &library[..length]).unwrap(), "{length}");
    }
    assert!(!check("text", &[b'x'; 200]).unwrap());
    // Every length field at its largest value.
    for at in [32, 56, 64 + 56 + 8, 64 + 56 + 32, 176, 180, 204, 208] {
        let mut bytes = library.clone();
        bytes[at..at + 4].fill(0xff);
        check("lengths", &bytes).unwrap();
    }
}

/// Offsets the system would refuse with an error of its own, not with the end of the file.
#[test]
fn an_offset_beyond_any_file_is_another_build() {
    let library = fixture_library(true);
    for offset in [u64::MAX, 1 << 63, i64::MAX as u64, i64::MAX as u64 - 8] {
        for at in [32, 64 + 56 + 8] {
            let mut bytes = library.clone();
            bytes[at..at + 8].copy_from_slice(&offset.to_le_bytes());
            assert!(!check("offset", &bytes).unwrap(), "{offset:#x} at {at}");
        }
    }
}

#[test]
fn a_missing_library_is_an_error_of_its_own() {
    let error = is_expected(&std::env::temp_dir().join("wlr-no-such-runtime")).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

/// Set `WLR_CEF_RUNTIME` to an unpacked CEF runtime.
#[test]
#[ignore = "requires the exact CEF runtime"]
fn the_real_runtime_is_the_expected_build() {
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("set WLR_CEF_RUNTIME");
    assert!(is_expected(Path::new(&runtime)).unwrap());
}
