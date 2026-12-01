//! Isolated CEF135 subprocess entry; use only through the owned host launcher.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "single dedicated subprocess entry into the version-checked CEF boundary"
)]
fn main() {
    use std::os::unix::fs::FileTypeExt;
    let arguments: Vec<_> = std::env::args_os().collect();
    if arguments
        .get(1)
        .is_some_and(|arg| arg == "--caps-bootstrap")
    {
        if let Err(error) = wlr_web::run_cef_bootstrap() {
            eprintln!("CEF resource bootstrap: {error}");
            std::process::exit(1);
        }
        return;
    }
    let subprocess = arguments
        .iter()
        .any(|arg| arg.to_string_lossy().starts_with("--type="));
    let abi_only = arguments.get(1).is_some_and(|arg| arg == "--abi-check");
    if !subprocess
        && !abi_only
        && [3, 4].iter().any(|fd| {
            !std::fs::metadata(format!("/proc/self/fd/{fd}"))
                .is_ok_and(|metadata| metadata.file_type().is_fifo())
        })
    {
        eprintln!(
            "CEF helper requires exclusively inherited command/frame pipes on fd3/fd4; use the owned host launcher"
        );
        std::process::exit(2);
    }
    if !subprocess && !abi_only && arguments.iter().any(|arg| arg == "--wlr-local-audio") {
        let fd = arguments.iter().find_map(|arg| {
            arg.to_str()?
                .strip_prefix("--wlr-pcm-fd=")?
                .parse::<i32>()
                .ok()
        });
        if !fd.is_some_and(|fd| {
            fd >= 5
                && std::fs::metadata(format!("/proc/self/fd/{fd}"))
                    .is_ok_and(|metadata| metadata.file_type().is_fifo())
        }) {
            eprintln!("CEF local audio requires its exclusively inherited dedicated PCM pipe");
            std::process::exit(2);
        }
    }
    // SAFETY: this executable calls the entry exactly once on its original main
    // thread before creating Rust resources. Host launcher exclusively supplies fd3/4,
    // and no other code owns them. ABI-only mode consumes no descriptors.
    if let Err(error) = unsafe { wlr_web::run_cef_helper() } {
        eprintln!("CEF helper: {error}");
        std::process::exit(1);
    }
}

/// The browser runtime exists on Linux only (decision `platform/cfg-module-boundary`).
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("CEF helper: the browser runtime is unsupported on this OS");
    std::process::exit(2);
}
