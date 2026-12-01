//! Seatbelt (the macOS kernel sandbox) profiles a worker applies to itself.
//!
//! A worker confines itself after its descriptors are open and before it reads
//! the first untrusted byte, with a profile that starts from `(deny default)`:
//! no network, no process creation, no Mach service lookup, no file access
//! except the exact paths a rule names. Bytes already open (stdin/stdout pipes)
//! stay usable.
//!
//! Why the worker and not the launcher: a sandbox applied between `fork` and
//! `exec` would run in a child of a multithreaded host, where only
//! async-signal-safe calls are allowed, and `sandbox_init` compiles the profile
//! (allocates, takes locks). It would also have to admit `exec` of the worker
//! and every library dyld then maps. The worker is a trusted executable and
//! confines itself before any authored input exists in it, which is the order
//! Chromium and OpenSSH (`sandbox-darwin.c`) use.
//!
//! The profile text is built here, portably, so its quoting is tested on every
//! OS; only [`confine`] is macOS. `sandbox_init(3)` is deprecated by Apple (as
//! is `sandbox-exec`), yet it is still exported by libSystem and used by
//! Chromium's Seatbelt layer. The supported replacement is App Sandbox
//! entitlements on a signed bundle (each helper with its own entitlements);
//! that waits for code signing. **[not verified on a Mac]**

use std::fmt::Write as _;
use std::path::Path;

/// Longest path a rule accepts, in bytes (macOS `PATH_MAX` is 1024).
pub const MAX_PATH_BYTES: usize = 1024;

/// A path that cannot be written into a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ProfileError {
    /// Not absolute, or has `.`/`..`, an empty component or a trailing `/`.
    #[error("seatbelt rule path must be absolute and normalized")]
    NotNormal,
    /// Not UTF-8 or contains a control character; never escaped, refused.
    #[error("seatbelt rule path must be UTF-8 without control characters")]
    Unrepresentable,
    /// Longer than [`MAX_PATH_BYTES`].
    #[error("seatbelt rule path exceeds {MAX_PATH_BYTES} bytes")]
    TooLong,
    /// A subtree rule for `/` would admit the whole file system.
    #[error("seatbelt subtree rule must not name the root directory")]
    WholeFileSystem,
}

/// One exception to `(deny default)`. Paths are the kernel's real paths
/// (`/private/var/...`, not the `/var` symlink): Seatbelt matches resolved
/// vnode paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule<'a> {
    /// Read the contents of exactly this file (`file-read-data`, literal).
    ReadFile(&'a Path),
    /// Write the contents of exactly this existing file (`file-write-data`,
    /// literal); creating, renaming or removing it stays denied.
    WriteFile(&'a Path),
    /// Read everything beneath this directory, metadata included
    /// (`file-read*`, subpath). For read-only system data such as zoneinfo.
    ReadTree(&'a Path),
}

/// Kernel parameters a worker may read: CPU count and topology, page and
/// cache-line size, CPU type and byte order (libSystem, the allocator and
/// `std`), OS version and variant (`os_variant` in libSystem), the process's
/// own CPU type and translation state. Modelled on Chromium's `common.sb`,
/// without host names, process tables (`kern.proc.*`, `kern.procargs2`),
/// boot time, UUIDs, network or VM statistics. A name missing here makes the
/// call fail with an error, not kill the worker. **[not verified on a Mac]**
pub const SYSCTL_NAMES: &[&str] = &[
    "hw.activecpu",
    "hw.ncpu",
    "hw.logicalcpu",
    "hw.logicalcpu_max",
    "hw.physicalcpu",
    "hw.physicalcpu_max",
    "hw.pagesize",
    "hw.pagesize_compat",
    "hw.cachelinesize",
    "hw.cachelinesize_compat",
    "hw.byteorder",
    "hw.cputype",
    "hw.cpusubtype",
    "hw.cpufamily",
    "kern.osproductversion",
    "kern.osrelease",
    "kern.osvariant_status",
    "kern.secure_kernel",
    "sysctl.proc_cputype",
    "sysctl.proc_translated",
];

/// Name prefixes a worker may read: CPU feature flags (`std_detect` on
/// aarch64 reads `hw.optional.arm.FEAT_*`) and per-performance-level CPU
/// counts (`hw.perflevel0.physicalcpu`, ...).
pub const SYSCTL_PREFIXES: &[&str] = &["hw.optional.", "hw.perflevel"];

/// SBPL text of a deny-default profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    text: String,
}

impl Profile {
    /// Computation only: everything denied except signalling itself (abort)
    /// and reading the named kernel parameters in [`SYSCTL_NAMES`] and
    /// [`SYSCTL_PREFIXES`] (decision `platform/macos-seatbelt-named-sysctls`).
    #[must_use]
    pub fn deny_default() -> Self {
        let mut text = String::from(
            "(version 1)\n(deny default)\n(allow signal (target self))\n(allow sysctl-read",
        );
        for name in SYSCTL_NAMES {
            write!(text, " (sysctl-name \"{name}\")").expect("writing to a String cannot fail");
        }
        for prefix in SYSCTL_PREFIXES {
            write!(text, " (sysctl-name-prefix \"{prefix}\")")
                .expect("writing to a String cannot fail");
        }
        text.push_str(")\n");
        Self { text }
    }

    /// Adds one exception.
    ///
    /// # Errors
    /// [`ProfileError`] when the path cannot be expressed exactly; nothing is
    /// added then.
    pub fn allow(mut self, rule: Rule<'_>) -> Result<Self, ProfileError> {
        let (operation, filter, path) = match rule {
            Rule::ReadFile(path) => ("file-read-data", "literal", path),
            Rule::WriteFile(path) => ("file-write-data", "literal", path),
            Rule::ReadTree(path) => ("file-read*", "subpath", path),
        };
        let quoted = quote(path)?;
        if matches!(rule, Rule::ReadTree(_)) && path.as_os_str() == "/" {
            return Err(ProfileError::WholeFileSystem);
        }
        writeln!(self.text, "(allow {operation} ({filter} {quoted}))")
            .expect("writing to a String cannot fail");
        Ok(self)
    }

    /// The SBPL source passed to the kernel.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

/// The path as an SBPL (Scheme) string literal: validated first, then only `\`
/// and `"` need escaping, because control characters were refused.
fn quote(path: &Path) -> Result<String, ProfileError> {
    let raw = path.to_str().ok_or(ProfileError::Unrepresentable)?;
    if raw.len() > MAX_PATH_BYTES {
        return Err(ProfileError::TooLong);
    }
    if raw.chars().any(char::is_control) {
        return Err(ProfileError::Unrepresentable);
    }
    // `Path::components` silently folds `//`, a trailing `/` and inner `.`;
    // the literal must equal what the kernel compares, so the raw segments
    // are checked and those forms refused, not folded.
    let normal = raw == "/"
        || (raw.starts_with('/')
            && raw[1..]
                .split('/')
                .all(|segment| !segment.is_empty() && segment != "." && segment != ".."));
    if !normal {
        return Err(ProfileError::NotNormal);
    }
    let mut quoted = String::with_capacity(raw.len() + 2);
    quoted.push('"');
    for character in raw.chars() {
        if matches!(character, '\\' | '"') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    Ok(quoted)
}

/// The kernel or libsandbox refused the profile.
#[cfg(target_os = "macos")]
#[derive(Debug, thiserror::Error)]
#[error("sandbox_init: {0}")]
pub struct ConfineError(String);

/// Applies `profile` to the calling process, irreversibly and for all its
/// threads. Call before reading untrusted input; on error the caller must exit
/// without reading it (fail closed). **[not verified on a Mac]**
///
/// # Errors
/// [`ConfineError`] with the libsandbox message (bounded).
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn confine(profile: &Profile) -> Result<(), ConfineError> {
    use std::ffi::{CStr, CString, c_char, c_int};

    // `<sandbox.h>` (macOS SDK), `sandbox_init(3)`: flags 0 means `profile`
    // is SBPL source, not a builtin name; on failure `*errorbuf` is a malloc'd
    // C string owned by the caller and released with `sandbox_free_error`.
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }
    const MESSAGE_BYTES: usize = 512;

    let text = CString::new(profile.text())
        .map_err(|_| ConfineError("profile contains NUL".to_owned()))?;
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: `text` is a live NUL-terminated string for the whole call and
    // `error` is a writable local out-pointer, the only memory sandbox_init
    // touches; it does not retain either pointer after returning.
    let status = unsafe { sandbox_init(text.as_ptr(), 0, &raw mut error) };
    if status == 0 {
        return Ok(());
    }
    let message = if error.is_null() {
        format!("refused with status {status}")
    } else {
        // SAFETY: on failure a non-null `error` is a NUL-terminated string
        // allocated by libsandbox; it is read here once, copied, and freed
        // exactly once below, never used afterwards.
        let text = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .chars()
            .take(MESSAGE_BYTES)
            .collect();
        // SAFETY: `error` came from sandbox_init and has not been freed.
        unsafe { sandbox_free_error(error) };
        text
    };
    Err(ConfineError(message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_default_profile_denies_everything_but_self_signal_and_named_sysctls() {
        let text = Profile::deny_default().text().to_owned();
        assert!(text.starts_with("(version 1)\n(deny default)\n"), "{text}");
        let allows: Vec<_> = text.lines().filter(|line| line.contains("allow")).collect();
        assert_eq!(allows.len(), 2, "{text}");
        assert_eq!(allows[0], "(allow signal (target self))");
        for forbidden in [
            "network",
            "process-exec",
            "process-fork",
            "mach-lookup",
            "file-write",
        ] {
            assert!(!text.contains(forbidden), "{forbidden} in {text}");
        }
    }

    /// Review 2026-11-23: an unfiltered `sysctl-read` also exposes process
    /// and host facts (`kern.proc.*`, `kern.procargs2`, `kern.hostname`);
    /// only named CPU, page and OS-version parameters are admitted.
    #[test]
    fn sysctl_read_is_limited_to_named_runtime_parameters() {
        let text = Profile::deny_default().text().to_owned();
        let rule = text
            .lines()
            .find(|line| line.starts_with("(allow sysctl-read"))
            .unwrap_or_else(|| panic!("no sysctl rule in {text}"));
        let filters: Vec<(&str, &str)> = rule
            .split("(sysctl-")
            .skip(1)
            .map(|filter| {
                let (kind, rest) = filter.split_once(' ').expect("filter kind");
                let name = rest
                    .strip_prefix('"')
                    .and_then(|rest| rest.split_once('"'))
                    .expect("quoted sysctl name")
                    .0;
                (kind, name)
            })
            .collect();
        assert!(!filters.is_empty(), "unfiltered: {rule}");
        assert_eq!(
            rule.matches('(').count(),
            filters.len() + 1,
            "only sysctl-name filters: {rule}"
        );
        for needed in ["hw.activecpu", "hw.ncpu", "hw.pagesize"] {
            assert!(filters.contains(&("name", needed)), "{needed} in {rule}");
        }
        assert!(filters.contains(&("name-prefix", "hw.optional.")), "{rule}");
        for (kind, name) in &filters {
            assert!(matches!(*kind, "name" | "name-prefix"), "{kind} in {rule}");
            if *kind == "name-prefix" {
                assert!(
                    (name.starts_with("hw.") && name.len() > "hw.".len() && name.ends_with('.'))
                        || *name == "hw.perflevel",
                    "broad prefix {name}"
                );
            }
            for private in [
                "kern.proc",
                "kern.hostname",
                "kern.boottime",
                "kern.uuid",
                "net.",
                "vm.",
            ] {
                assert!(!name.starts_with(private), "{name} in {rule}");
            }
        }
    }

    #[test]
    fn rules_name_exact_operations_and_filters() {
        let profile = Profile::deny_default()
            .allow(Rule::ReadFile(Path::new(
                "/private/var/folders/x/T/wallarium/request.json",
            )))
            .unwrap()
            .allow(Rule::WriteFile(Path::new(
                "/private/var/folders/x/T/wallarium/response.json",
            )))
            .unwrap()
            .allow(Rule::ReadTree(Path::new("/usr/share/zoneinfo")))
            .unwrap();
        let text = profile.text();
        assert!(text.contains(
            "(allow file-read-data (literal \"/private/var/folders/x/T/wallarium/request.json\"))\n"
        ));
        assert!(text.contains(
            "(allow file-write-data (literal \"/private/var/folders/x/T/wallarium/response.json\"))\n"
        ));
        assert!(text.contains("(allow file-read* (subpath \"/usr/share/zoneinfo\"))\n"));
    }

    #[test]
    fn quotes_and_backslashes_are_escaped_so_a_path_cannot_close_the_string() {
        let hostile = Path::new("/tmp/a\")) (allow default) ((x \"\\");
        let text = Profile::deny_default()
            .allow(Rule::ReadFile(hostile))
            .unwrap()
            .text()
            .to_owned();
        let line = text.lines().last().unwrap();
        assert_eq!(
            line,
            r#"(allow file-read-data (literal "/tmp/a\")) (allow default) ((x \"\\"))"#
        );
        // A Scheme reader recovers exactly the path, and the form closes
        // right after the literal: nothing leaked out of the string.
        let (decoded, tail) = read_literal(line.split_once('"').unwrap().1);
        assert_eq!(decoded, hostile.to_str().unwrap());
        assert_eq!(tail, "))");
    }

    /// Reads a Scheme string body up to its closing quote; returns the value
    /// and what follows the quote.
    fn read_literal(body: &str) -> (String, &str) {
        let mut value = String::new();
        let mut chars = body.char_indices();
        while let Some((index, character)) = chars.next() {
            match character {
                '\\' => value.push(chars.next().unwrap().1),
                '"' => return (value, &body[index + 1..]),
                other => value.push(other),
            }
        }
        panic!("unterminated literal: {body}")
    }

    #[test]
    fn unrepresentable_or_non_normal_paths_are_refused_not_folded() {
        use std::os::unix::ffi::OsStrExt;
        let cases: [(&[u8], ProfileError); 10] = [
            (b"relative/file", ProfileError::NotNormal),
            (b"/a/../etc/passwd", ProfileError::NotNormal),
            (b"/a/./b", ProfileError::NotNormal),
            (b"/a//b", ProfileError::NotNormal),
            (b"/a/b/", ProfileError::NotNormal),
            (b"", ProfileError::NotNormal),
            (b"/a\nb", ProfileError::Unrepresentable),
            (b"/a\0b", ProfileError::Unrepresentable),
            (b"/a\x7fb", ProfileError::Unrepresentable),
            (b"/a\xffb", ProfileError::Unrepresentable),
        ];
        for (raw, expected) in cases {
            let path = Path::new(std::ffi::OsStr::from_bytes(raw));
            assert_eq!(
                Profile::deny_default().allow(Rule::ReadFile(path)),
                Err(expected),
                "{raw:?}"
            );
        }
        let long = format!("/{}", "a".repeat(MAX_PATH_BYTES));
        assert_eq!(
            Profile::deny_default().allow(Rule::ReadFile(Path::new(&long))),
            Err(ProfileError::TooLong)
        );
        assert_eq!(
            Profile::deny_default().allow(Rule::ReadTree(Path::new("/"))),
            Err(ProfileError::WholeFileSystem)
        );
    }
}
