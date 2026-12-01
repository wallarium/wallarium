//! Trusted system tools of the browser sandbox, resolved once per configuration.
//!
//! Host-side tools (bubblewrap, systemd) run on the host. `timeout` and `sh` run
//! inside the sandbox, which projects only the host `/usr`, so their whole
//! resolution must stay beneath `/usr`. Each comes from `WLR_TOOL_<NAME>` (absolute)
//! or the fixed system directories; `PATH` is never used.
//!
//! The systemd clients serve only the scoped path: their resolution failure is
//! kept as a reason, not an error, so a contained launch never depends on them.

use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};

use wlr_host_env::{TrustedExecutable, Visibility};

use crate::WebError;

/// Resolves one trusted tool by name, `WLR_TOOL_*` setting and visibility; tests
/// pass a table instead of the host.
type Resolver<'a> = &'a dyn Fn(&str, &'static str, Visibility) -> Result<PathBuf, WebError>;

fn resolve(name: &str, setting: &'static str, visibility: Visibility) -> Result<PathBuf, WebError> {
    TrustedExecutable::resolve(name, setting, visibility)
        .map(|tool| tool.path().to_owned())
        .map_err(|error| WebError::IsolationUnavailable(format!("trusted {name}: {error}")))
}

/// Tools that set up and supervise one sandbox: bubblewrap and its in-sandbox
/// deadline and fd-routing shell.
#[derive(Clone, Debug)]
pub(crate) struct SandboxTools {
    pub(crate) bwrap: PathBuf,
    /// Runs inside the sandbox.
    pub(crate) timeout: PathBuf,
    /// Runs inside the sandbox.
    pub(crate) sh: PathBuf,
}

impl SandboxTools {
    /// Also refuses a host whose layout the shared profile cannot project.
    pub(crate) fn resolve() -> Result<Self, WebError> {
        Self::resolve_on(crate::sandbox::host_root()?.as_fd(), &resolve)
    }

    /// The host is `root` (its `/` descriptor) and `resolve`; the layout check
    /// comes before any tool.
    fn resolve_on(root: BorrowedFd<'_>, resolve: Resolver<'_>) -> Result<Self, WebError> {
        crate::sandbox::require_merged_usr(root)?;
        Ok(Self {
            bwrap: resolve("bwrap", "WLR_TOOL_BWRAP", Visibility::Host)?,
            timeout: resolve("timeout", "WLR_TOOL_TIMEOUT", Visibility::Usr)?,
            sh: resolve("sh", "WLR_TOOL_SH", Visibility::Usr)?,
        })
    }
}

/// A user-manager client (`systemd-run`, `systemctl`) of the scoped path.
/// A contained launch never runs it, so a host without it, or with an
/// untrusted one, still resolves; the scoped path reports the reason.
#[derive(Clone, Debug)]
pub(crate) enum ScopeTool {
    Resolved(PathBuf),
    Unavailable(String),
}

impl ScopeTool {
    fn from_resolution(resolution: Result<PathBuf, WebError>) -> Self {
        match resolution {
            Ok(path) => Self::Resolved(path),
            Err(error) => Self::Unavailable(error.to_string()),
        }
    }

    /// The trusted path, or `IsolationUnavailable` with the resolution failure.
    pub(crate) fn path(&self) -> Result<&Path, WebError> {
        match self {
            Self::Resolved(path) => Ok(path),
            Self::Unavailable(reason) => Err(WebError::IsolationUnavailable(reason.clone())),
        }
    }
}

/// Sandbox tools plus the user-manager clients for owned resource scopes.
#[derive(Clone, Debug)]
pub(crate) struct CefTools {
    pub(crate) sandbox: SandboxTools,
    /// Only the scoped (non-contained) path runs it.
    pub(crate) systemd_run: ScopeTool,
    /// Only the scoped (non-contained) path runs it.
    pub(crate) systemctl: ScopeTool,
    /// The software renderer's projection with the retained system Vulkan
    /// loader; `None` only for configurations that are never launched.
    pub(crate) software: Option<std::sync::Arc<crate::cef_gpu::SoftwareRenderer>>,
}

impl CefTools {
    pub(crate) fn resolve() -> Result<Self, WebError> {
        let (sandbox, systemd_run, systemctl) =
            Self::resolve_tools(crate::sandbox::host_root()?.as_fd(), &resolve)?;
        Ok(Self {
            sandbox,
            systemd_run,
            systemctl,
            software: Some(std::sync::Arc::new(
                crate::cef_gpu::SoftwareRenderer::open_system()?,
            )),
        })
    }

    /// Every tool of [`Self::resolve`] on the host `root` + `resolve`: sandbox
    /// tools are required, the systemd clients only recorded.
    fn resolve_tools(
        root: BorrowedFd<'_>,
        resolve: Resolver<'_>,
    ) -> Result<(SandboxTools, ScopeTool, ScopeTool), WebError> {
        Ok((
            SandboxTools::resolve_on(root, resolve)?,
            ScopeTool::from_resolution(resolve(
                "systemd-run",
                "WLR_TOOL_SYSTEMD_RUN",
                Visibility::Host,
            )),
            ScopeTool::from_resolution(resolve(
                "systemctl",
                "WLR_TOOL_SYSTEMCTL",
                Visibility::Host,
            )),
        ))
    }
}

#[cfg(test)]
impl CefTools {
    /// Placeholder paths for configurations that are never launched.
    pub(crate) fn unexecuted() -> Self {
        Self {
            sandbox: SandboxTools {
                bwrap: PathBuf::from("not-executed"),
                timeout: PathBuf::from("not-executed"),
                sh: PathBuf::from("not-executed"),
            },
            systemd_run: ScopeTool::Resolved(PathBuf::from("not-executed")),
            systemctl: ScopeTool::Resolved(PathBuf::from("not-executed")),
            software: None,
        }
    }
}

/// The resource bootstrap runs with a cleared environment and receives the
/// sandbox program from its trusted launcher; it re-admits that path under the
/// same policy instead of comparing with one fixed location.
pub(crate) fn verify_bootstrap_sandbox(program: &Path) -> Result<(), WebError> {
    TrustedExecutable::verify(program, Visibility::Host)
        .map(drop)
        .map_err(|error| {
            WebError::IsolationUnavailable(format!(
                "bootstrap requires a trusted bubblewrap executable: {error}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fake host root: `links` are (name, target) symlinks, `dirs` directories.
    struct FakeRoot(PathBuf);

    impl FakeRoot {
        fn new(links: &[(&str, &str)], dirs: &[&str]) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "wlr-web-root-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            for (name, target) in links {
                std::os::unix::fs::symlink(target, path.join(name)).unwrap();
            }
            for name in dirs {
                std::fs::create_dir(path.join(name)).unwrap();
            }
            Self(path)
        }

        fn merged() -> Self {
            Self::new(
                &[("bin", "usr/bin"), ("lib", "usr/lib"), ("sbin", "usr/bin")],
                &["usr"],
            )
        }

        fn fd(&self) -> std::fs::File {
            std::fs::File::open(&self.0).unwrap()
        }
    }

    impl Drop for FakeRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Every tool resolves to `/fake/<name>` except the `missing` ones.
    fn host_without<'a>(
        missing: &'a [&'a str],
        asked: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(&str, &'static str, Visibility) -> Result<PathBuf, WebError> + 'a {
        move |name, _setting, _visibility| {
            asked.borrow_mut().push(name.to_owned());
            if missing.contains(&name) {
                Err(WebError::IsolationUnavailable(format!(
                    "trusted {name}: not found"
                )))
            } else {
                Ok(PathBuf::from(format!("/fake/{name}")))
            }
        }
    }

    /// A host without systemd still resolves (contained launches never run
    /// it); the scoped path gets the reason. A missing sandbox tool refuses.
    #[test]
    fn systemd_clients_are_optional_but_sandbox_tools_are_not() {
        let root = FakeRoot::merged();
        let asked = std::cell::RefCell::default();
        let (sandbox, systemd_run, systemctl) = CefTools::resolve_tools(
            root.fd().as_fd(),
            &host_without(&["systemd-run", "systemctl"], &asked),
        )
        .expect("contained launches do not need systemd");
        assert_eq!(sandbox.bwrap, Path::new("/fake/bwrap"));
        for (tool, name) in [(&systemd_run, "systemd-run"), (&systemctl, "systemctl")] {
            let error = tool.path().expect_err("the scoped path cannot run it");
            assert!(
                matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains(&format!("{name}: not found"))),
                "{error:?}"
            );
        }
        for missing in ["bwrap", "timeout", "sh"] {
            let asked = std::cell::RefCell::default();
            let error =
                CefTools::resolve_tools(root.fd().as_fd(), &host_without(&[missing], &asked))
                    .err()
                    .unwrap_or_else(|| panic!("{missing} is required"));
            assert!(
                matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains(missing)),
                "{error:?}"
            );
        }
    }

    /// The layout check reads the given root and refuses before any tool is
    /// resolved; links into `/usr` and absent entries pass.
    #[test]
    fn split_usr_root_refuses_before_any_tool() {
        let asked = std::cell::RefCell::default();
        let split = FakeRoot::new(
            &[("bin", "usr/bin"), ("sbin", "/opt/sbin")],
            &["usr", "lib"],
        );
        let error = SandboxTools::resolve_on(split.fd().as_fd(), &host_without(&[], &asked))
            .expect_err("split /usr");
        let WebError::IsolationUnavailable(reason) = &error else {
            panic!("{error:?}");
        };
        assert!(reason.contains("merged /usr"), "{reason}");
        assert!(reason.contains("/lib is a directory"), "{reason}");
        assert!(reason.contains("/sbin links to /opt/sbin"), "{reason}");
        assert!(!reason.contains("/bin "), "{reason}");
        assert!(asked.borrow().is_empty(), "{:?}", asked.borrow());

        let merged = FakeRoot::merged();
        let tools = SandboxTools::resolve_on(merged.fd().as_fd(), &host_without(&[], &asked))
            .expect("merged /usr, no /lib64");
        assert_eq!(tools.sh, Path::new("/fake/sh"));
        assert_eq!(*asked.borrow(), ["bwrap", "timeout", "sh"]);
    }

    #[test]
    fn unresolved_scope_tool_is_not_a_resolution_error_but_fails_its_use() {
        let tool = ScopeTool::from_resolution(Err(WebError::IsolationUnavailable(
            "trusted systemd-run: not found".into(),
        )));
        let error = tool.path().expect_err("the scoped path cannot run it");
        assert!(
            matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains("systemd-run: not found")),
            "{error:?}"
        );
        let tool = ScopeTool::from_resolution(Ok(PathBuf::from("/usr/bin/systemctl")));
        assert_eq!(
            tool.path().expect("resolved"),
            Path::new("/usr/bin/systemctl")
        );
    }
}
