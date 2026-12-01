//! The host's local timezone as an IANA name, and the zone-name syntax rule.
//!
//! Order (decision `platform/local-timezone-adapter`):
//! 1. `TZ` from the environment, when set: POSIX makes it the per-process override
//!    of the system default. Empty `TZ` is UTC (glibc); a leading `:` is dropped;
//!    an absolute path is read like the `/etc/localtime` target below. A value that
//!    is not an IANA name (a POSIX rule such as `CET-1CEST,M3.5.0`) is an error:
//!    the process clock follows it, so `/etc/localtime` would be a different zone.
//! 2. The `/etc/localtime` symlink, which systemd-timedated (`timedatectl
//!    set-timezone`) and the macOS Date & Time settings write. Links are followed
//!    one hop at a time; the zone is what follows the last `zoneinfo` component of
//!    the first hop target that has one (`posix/`, `right/` dropped):
//!    - Linux: `/usr/share/zoneinfo/<Zone>` or relative `../usr/share/zoneinfo/<Zone>`;
//!      NixOS `/etc/zoneinfo/<Zone>` (→ `/etc/static/zoneinfo` → Nix store).
//!    - macOS: `/var/db/timezone/zoneinfo/<Zone>` (10.13+), earlier
//!      `/usr/share/zoneinfo/<Zone>` [не проверено на Mac].
//!
//! A regular file at `/etc/localtime` (a copied zone file) has no name: that is
//! an error, not UTC. Elsewhere (Windows) the lookup is [`SysError::Unsupported`].
//!
//! The name comes from the file system and the environment, so it is checked by
//! [`is_zone_name`] before it is returned.

use std::path::{Component, Path, PathBuf};

use crate::SysError;

/// Longest accepted zone name in bytes; the longest IANA name is about 30.
pub const MAX_ZONE_NAME: usize = 128;

/// Zone name substituted for an empty `TZ` (glibc: empty `TZ` means UTC).
const UTC: &str = "UTC";

/// Where [`local`] found the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZoneSource {
    /// The `TZ` environment variable.
    TzVariable,
    /// The target of this symlink (`/etc/localtime`).
    Link(PathBuf),
}

/// The host's local zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalZone {
    /// IANA name accepted by [`is_zone_name`], for example `Europe/Moscow`.
    pub name: String,
    /// Where the name came from, for diagnostics.
    pub source: ZoneSource,
}

/// Whether `name` is syntactically an IANA zone name: 1..=[`MAX_ZONE_NAME`]
/// bytes of ASCII letters, digits and `_ - +`, in `/`-separated components that
/// are neither empty nor `.`/`..`, and not starting with `-`. It says nothing
/// about whether the zone exists; see [`zone_installed`].
#[must_use]
pub fn is_zone_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_ZONE_NAME
        && name.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.starts_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-+".contains(&byte))
        })
}

/// Whether the zone file `name` exists in one of this OS's zoneinfo directories
/// ([`ZONEINFO_DIRS`]). Names failing [`is_zone_name`] are never looked up.
#[must_use]
pub fn zone_installed(name: &str) -> bool {
    is_zone_name(name)
        && ZONEINFO_DIRS
            .iter()
            .any(|dir| Path::new(dir).join(name).is_file())
}

/// Zoneinfo directories searched by [`zone_installed`].
#[cfg(target_os = "linux")]
pub const ZONEINFO_DIRS: &[&str] = &["/usr/share/zoneinfo", "/etc/zoneinfo"];
/// Zoneinfo directories searched by [`zone_installed`] [не проверено на Mac].
#[cfg(target_os = "macos")]
pub const ZONEINFO_DIRS: &[&str] = &["/var/db/timezone/zoneinfo", "/usr/share/zoneinfo"];
/// Zoneinfo directories searched by [`zone_installed`]: none on this OS.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub const ZONEINFO_DIRS: &[&str] = &[];

/// The host's local timezone (order in the module documentation).
///
/// # Errors
/// [`SysError::Unsupported`] off Linux and macOS; [`SysError::InvalidSetting`]
/// for a `TZ` that names no IANA zone; [`SysError::NotFound`] without
/// `/etc/localtime`; [`SysError::Untrusted`] when it is not a symlink into a
/// zoneinfo tree or the name fails [`is_zone_name`]; [`SysError::Io`] otherwise.
pub fn local() -> Result<LocalZone, SysError> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(SysError::Unsupported("local timezone lookup"));
    }
    if let Some(value) = std::env::var_os("TZ") {
        let value = value
            .to_str()
            .ok_or(SysError::InvalidSetting {
                setting: "TZ",
                reason: "not UTF-8",
            })
            .and_then(|value| {
                zone_from_tz(value).map_err(|reason| SysError::InvalidSetting {
                    setting: "TZ",
                    reason,
                })
            })?;
        return match value {
            TzValue::Name(name) => Ok(LocalZone {
                name,
                source: ZoneSource::TzVariable,
            }),
            TzValue::Path(path) => from_link(&path),
        };
    }
    from_link(Path::new("/etc/localtime"))
}

/// Hops followed from `/etc/localtime` before giving up.
const MAX_HOPS: usize = 8;

fn from_link(link: &Path) -> Result<LocalZone, SysError> {
    let mut current = link.to_path_buf();
    for _ in 0..MAX_HOPS {
        let target = match std::fs::read_link(&current) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(SysError::NotFound {
                    name: "timezone".into(),
                    searched: current.display().to_string(),
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                let reason = if current == link {
                    "a regular file, not a symlink to a named zone"
                } else {
                    "symlink chain ends outside a zoneinfo directory"
                };
                return Err(SysError::Untrusted {
                    path: current,
                    reason,
                });
            }
            Err(error) => return Err(SysError::io(current, error)),
        };
        let parent = current.parent().unwrap_or(Path::new("/"));
        let absolute = lexical_absolute(parent, &target);
        if let Some(name) = zone_from_target(&absolute) {
            return if is_zone_name(&name) {
                Ok(LocalZone {
                    name,
                    source: ZoneSource::Link(link.to_path_buf()),
                })
            } else {
                Err(SysError::Untrusted {
                    path: absolute,
                    reason: "zone name has forbidden characters or length",
                })
            };
        }
        current = absolute;
    }
    Err(SysError::Untrusted {
        path: link.to_path_buf(),
        reason: "too many symlink hops",
    })
}

/// What a `TZ` value points at.
#[derive(Debug, PartialEq, Eq)]
enum TzValue {
    /// A checked zone name.
    Name(String),
    /// An absolute path outside a zoneinfo tree, such as the common
    /// `TZ=:/etc/localtime`: read as a link.
    Path(PathBuf),
}

/// Reads a `TZ` value: empty is UTC, a leading `:` is dropped, an absolute path
/// is read like a link target, anything else must be an IANA name.
fn zone_from_tz(value: &str) -> Result<TzValue, &'static str> {
    if value.is_empty() {
        return Ok(TzValue::Name(UTC.into()));
    }
    let value = value.strip_prefix(':').unwrap_or(value);
    if value.starts_with('/') {
        let path = lexical_absolute(Path::new("/"), Path::new(value));
        return match zone_from_target(&path) {
            Some(name) if is_zone_name(&name) => Ok(TzValue::Name(name)),
            Some(_) => Err("zone name has forbidden characters or length"),
            None => Ok(TzValue::Path(path)),
        };
    }
    if is_zone_name(value) {
        Ok(TzValue::Name(value.into()))
    } else {
        Err("not an IANA zone name (POSIX rule strings are not supported)")
    }
}

/// `target` made absolute against `base` with `.`/`..` removed lexically
/// (a symlink target is resolved against its link's directory).
fn lexical_absolute(base: &Path, target: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in base.join(target).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// The zone name in an absolute, normalized zone-file path: the components after
/// the last `zoneinfo`, without a leading `posix`/`right`. `None` when there is no
/// such component, nothing follows it, or a component is not UTF-8.
fn zone_from_target(path: &Path) -> Option<String> {
    let parts = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let marker = parts.iter().rposition(|part| *part == "zoneinfo")?;
    let mut zone = &parts[marker + 1..];
    if let [first, rest @ ..] = zone
        && matches!(*first, "posix" | "right")
    {
        zone = rest;
    }
    (!zone.is_empty()).then(|| zone.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_names_follow_the_iana_syntax() {
        for name in [
            "UTC",
            "Europe/Moscow",
            "America/Argentina/Buenos_Aires",
            "Etc/GMT+5",
            "Etc/GMT-14",
            "EST5EDT",
            "America/Port-au-Prince",
        ] {
            assert!(is_zone_name(name), "{name}");
        }
        let long = "A".repeat(MAX_ZONE_NAME + 1);
        for name in [
            "",
            "/Europe/Moscow",
            "Europe/Moscow/",
            "Europe//Moscow",
            "Europe/./Moscow",
            "../etc/passwd",
            "Europe/..",
            "Europe/Mos cow",
            "Europe/Moscow\n",
            "Europe\\Moscow",
            "Европа/Москва",
            "-Europe",
            "Europe/-x",
            "CET-1CEST,M3.5.0",
            "<+03>-3",
            long.as_str(),
        ] {
            assert!(!is_zone_name(name), "{name:?}");
        }
        assert!(is_zone_name(&"A".repeat(MAX_ZONE_NAME)));
    }

    #[test]
    fn link_targets_give_zone_names() {
        let etc = Path::new("/etc");
        for (target, zone) in [
            ("/usr/share/zoneinfo/Europe/Moscow", "Europe/Moscow"),
            (
                "../usr/share/zoneinfo/Asia/Yekaterinburg",
                "Asia/Yekaterinburg",
            ),
            ("/usr/share/zoneinfo/posix/Europe/Berlin", "Europe/Berlin"),
            ("/usr/share/zoneinfo/right/UTC", "UTC"),
            // NixOS: direct symlink into /etc/zoneinfo, or deeper into the store.
            ("/etc/zoneinfo/Europe/Berlin", "Europe/Berlin"),
            ("zoneinfo/America/New_York", "America/New_York"),
            ("/etc/static/zoneinfo/Asia/Tokyo", "Asia/Tokyo"),
            (
                "/nix/store/0123abcd-tzdata-2025b/share/zoneinfo/Australia/Sydney",
                "Australia/Sydney",
            ),
            // macOS 10.13+ [не проверено на Mac].
            (
                "/var/db/timezone/zoneinfo/America/Sao_Paulo",
                "America/Sao_Paulo",
            ),
            (
                "/private/var/db/timezone/tz/2025b.1.0/zoneinfo/Europe/London",
                "Europe/London",
            ),
        ] {
            let absolute = lexical_absolute(etc, Path::new(target));
            assert_eq!(
                zone_from_target(&absolute).as_deref(),
                Some(zone),
                "{target}"
            );
        }
        for target in [
            "/usr/share/zoneinfo",
            "/usr/share/zoneinfo/",
            "/usr/share/zoneinfo/posix",
            "/usr/share/zoneinfo/../../../etc/passwd",
            "/etc/static/localtime",
            "../var/lib/localtime",
        ] {
            let absolute = lexical_absolute(etc, Path::new(target));
            assert_eq!(zone_from_target(&absolute), None, "{target}");
        }
    }

    #[test]
    fn tz_values_follow_posix_and_glibc() {
        let name = |zone: &str| Ok(TzValue::Name(zone.into()));
        assert_eq!(zone_from_tz(""), name("UTC"));
        assert_eq!(zone_from_tz("Europe/Moscow"), name("Europe/Moscow"));
        assert_eq!(zone_from_tz(":Asia/Omsk"), name("Asia/Omsk"));
        assert_eq!(
            zone_from_tz(":/usr/share/zoneinfo/Europe/Paris"),
            name("Europe/Paris")
        );
        assert_eq!(
            zone_from_tz("/etc/zoneinfo/Europe/Paris"),
            name("Europe/Paris")
        );
        assert_eq!(
            zone_from_tz(":/etc/localtime"),
            Ok(TzValue::Path("/etc/localtime".into()))
        );
        for value in ["CET-1CEST,M3.5.0", "<+03>-3", "../Europe/Paris", ":"] {
            assert!(zone_from_tz(value).is_err(), "{value}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_chains_resolve_hop_by_hop() {
        let dir = std::env::temp_dir().join(format!("wlr-host-env-tz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("store/share/zoneinfo/Europe")).expect("temp tree");
        std::fs::write(dir.join("store/share/zoneinfo/Europe/Riga"), b"TZif").expect("zone");
        // localtime -> static/localtime -> store/share/zoneinfo/Europe/Riga
        std::fs::create_dir_all(dir.join("static")).expect("static dir");
        std::os::unix::fs::symlink(
            "../store/share/zoneinfo/Europe/Riga",
            dir.join("static/localtime"),
        )
        .expect("hop 2");
        std::os::unix::fs::symlink("static/localtime", dir.join("localtime")).expect("hop 1");
        std::fs::write(dir.join("copied"), b"TZif").expect("copied zone");
        std::os::unix::fs::symlink("copied", dir.join("to-copied")).expect("to copied");

        let zone = from_link(&dir.join("localtime")).expect("named zone");
        assert_eq!(zone.name, "Europe/Riga");
        assert!(matches!(
            from_link(&dir.join("copied")),
            Err(SysError::Untrusted { .. })
        ));
        assert!(matches!(
            from_link(&dir.join("to-copied")),
            Err(SysError::Untrusted { .. })
        ));
        assert!(matches!(
            from_link(&dir.join("absent")),
            Err(SysError::NotFound { .. })
        ));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
