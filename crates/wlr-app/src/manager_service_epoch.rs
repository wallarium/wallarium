//! The service this manager runs as: its attestation at the start, what its
//! launches keep contained, and who may stop it. Lives as long as the manager;
//! nothing of it is saved (decision `manager/start-waits-only-for-living`).
use super::*;
use crate::service_supervisor::{self as supervisor, PinnedProcess, process};
use std::path::Component;

const COVERAGE: &str = "actual-scene-shared-web-service-contained-v3";
/// How the epoch admits one worker launch (decision `shared/epoch-covers-video`).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Admission {
    /// A Scene or Video worker inside the service scope; the worker must
    /// dispatch exactly this kind (`Containment::Native`).
    Contained(wlr_content::ProjectKind),
    /// A Web worker under the delegated service: an independent launch or
    /// one group whose generation holds its browser scope (decision
    /// `shared/web-groups`); the worker dispatches only Web.
    Web,
    Unsupported,
}

/// Coverage codes of an epoch that no longer covers its service (decision
/// `shared/epoch-covers-video`): kebab-case, shown in `service_recovery.coverage` and in the Shared
/// ExecStop refusal.
const UNSUPPORTED_BACKEND: &str = "unsupported-backend";
const UNCONTAINED_LAUNCH: &str = "unsupported-uncontained-launch";

/// Kinds whose worker runs entirely inside the service cgroup (the held
/// generation scope of `manager_owned_scope` admits the same pair), so the
/// census proves their end like the manager's own.
fn contained_kind(kind: Option<wlr_content::ProjectKind>) -> bool {
    matches!(
        kind,
        Some(wlr_content::ProjectKind::Scene | wlr_content::ProjectKind::Video)
    )
}

/// How the manager's start-up restore (decision `manager/serve-starts-saved-intent`) treats the saved intent.
pub(crate) enum StartupApply {
    /// An ordinary Apply: every requested assignment becomes enabled.
    Ordinary,
    /// Nothing to start: answer with the current status.
    Hold,
    /// Only these saved-enabled outputs of an unchanged desired state start.
    Subset(BTreeSet<String>),
}

pub(crate) struct Epoch {
    /// `None`: this is not a service the manager can attest.
    owner: Option<Value>,
    coverage: Coverage,
}

/// Whether every launch of this service stayed inside its process area.
enum Coverage {
    Whole,
    Lost { code: &'static str, reason: String },
}

struct Current {
    owner: Value,
    scope: cgroup::Group,
}

fn absolute(text: String) -> Result<PathBuf> {
    let path = PathBuf::from(text);
    ensure!(
        path.is_absolute()
            && path
                .components()
                .all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
        "invalid proof path"
    );
    Ok(path)
}

fn command_property(value: &str, launcher: &Path, action: &str) -> bool {
    let Some(path) = launcher.to_str() else {
        return false;
    };
    value.matches("path=").count() == 1
        && value.contains(&format!("path={path} ;"))
        && value.contains(&format!("argv[]={path} {action} ;"))
        && value.contains("ignore_errors=no")
}
/// ExecStartPost must be absent (decision `manager/service-contract-no-execstartpost`): the manager restores its
/// saved intent at serve (707), so no unit command runs after it starts.
/// systemctl omits the property or shows it empty; both pin as empty.
fn start_post_policy(value: Option<&str>) -> Option<String> {
    match value {
        None | Some("") => Some(String::new()),
        Some(_) => None,
    }
}
/// The service launcher is accepted by contract, not by its text (decision
/// 618): ExecStart/ExecStop name it with serve/stop (`command_property`), there
/// is no ExecStartPost (708), and the file and every directory to it belong to this
/// user or root and are writable by nobody else. That it runs this engine is a
/// kernel fact checked in `Current::probe`: the manager is the unit's MainPID
/// and a child of the authenticated user-systemd, so the ExecStart process
/// exec'd into this executable. Quiesce is checked on the actual
/// peer process.
fn trusted_launcher(launcher: &Path) -> Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    TrustedExecutable::verify_owned(launcher, uid)
        .context("service launcher is not a protected file of this user or root")?;
    Ok(())
}
// systemctl show omits these unset Exec* properties, including with --all.
// Only these forbidden optional hooks can be canonicalized from absence to empty.
const OPTIONAL_HOOKS: [&str; 4] = [
    "ExecStartPre",
    "ExecStopPost",
    "ExecCondition",
    "ExecReload",
];
fn normalize_optional_hooks(properties: &mut BTreeMap<String, String>) -> Result<()> {
    for key in OPTIONAL_HOOKS {
        ensure!(
            properties.get(key).is_none_or(String::is_empty),
            "unsupported configured service hook: {key}"
        );
    }
    for key in OPTIONAL_HOOKS {
        properties.entry(key.to_owned()).or_default();
    }
    Ok(())
}

/// Refuses a loaded unit whose properties the manager does not rely on
/// safely. Drop-ins are not a reason of their own: `systemctl show` reports
/// the properties with every drop-in applied, so one that changes what is
/// checked here is refused by that property, and distributions ship drop-ins
/// for all services (Fedora's `service.d/10-timeout-abort.conf`).
fn supported_policy(properties: &BTreeMap<String, String>) -> Result<()> {
    let get = |key: &str| {
        properties
            .get(key)
            .map(String::as_str)
            .with_context(|| format!("missing service {key}"))
    };
    ensure!(
        get("KillMode")? == "control-group"
            && supported_restart(get("Restart")?)
            && get("ExecStartPre")?.is_empty()
            && get("ExecStopPost")?.is_empty()
            && get("ExecCondition")?.is_empty()
            && get("ExecReload")?.is_empty()
            && matches!(get("Type")?, "notify" | "exec" | "simple"),
        "unsupported service admission policy"
    );
    Ok(())
}

impl Current {
    fn probe(store: &Store, directory: &Path) -> Result<Self> {
        let pid = std::process::id();
        let (host_pid, start) = process(pid)
            .context("reading own process kernel parent/lifetime")?
            .context("own process missing")?;
        let host_start = process(host_pid)
            .context("reading user-systemd parent lifetime")?
            .context("user service manager missing")?
            .1;
        supervisor::attest_user_systemd_parent(
            &Lifetime {
                pid: host_pid,
                starttime: host_start,
            },
            &Lifetime {
                pid,
                starttime: start,
            },
        )?;
        let mut path = cgroup::own_path().context("reading own unified service membership")?;
        let delegated = path.file_name().is_some_and(|name| name == "manager");
        if delegated {
            path = path
                .parent()
                .context("service parent missing")?
                .to_path_buf();
        }
        let unit = path
            .file_name()
            .and_then(|s| s.to_str())
            .context("unit missing")?
            .to_owned();
        ensure!(
            unit.ends_with(".service")
                && unit
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
            "not an immediate ordinary service"
        );
        ensure!(
            path.to_str().is_some_and(supervisor::in_own_user_service),
            "not own user service"
        );
        let mut unit_state =
            supervisor::unit_properties(&unit, Instant::now() + supervisor::UNIT_QUERY_WAIT)
                .context("querying actual current-service unit policy")?;
        normalize_optional_hooks(&mut unit_state)?;
        let get = |key: &str| {
            unit_state
                .get(key)
                .map(String::as_str)
                .with_context(|| format!("missing service {key}"))
        };
        let invocation = supervisor::invocation_id().context("not a service invocation")?;
        ensure!(
            invocation.len() == 32
                && invocation.bytes().all(|b| b.is_ascii_hexdigit())
                && get("InvocationID")? == invocation
                && get("MainPID")? == pid.to_string()
                && get("Id")? == unit
                && get("ControlGroup")? == path.to_str().context("nonUTF8 cgroup")?,
            "current service identity mismatch"
        );
        supported_policy(&unit_state)?;
        ensure!(
            matches!(get("ActiveState")?, "active" | "activating")
                && matches!(get("SubState")?, "running" | "start" | "start-post"),
            "service is not starting/running"
        );
        ensure!(
            if delegated {
                get("Delegate")? == "yes" && get("DelegateSubgroup")? == "manager"
            } else {
                get("Delegate")? == "no" && get("DelegateSubgroup")?.is_empty()
            },
            "launcher membership and actual delegation policy differ"
        );
        let start_property = get("ExecStart")?;
        let launcher = absolute(
            start_property
                .split("path=")
                .nth(1)
                .and_then(|s| s.split(" ;").next())
                .context("launcher property missing")?
                .to_owned(),
        )?;
        let start_post = start_post_policy(unit_state.get("ExecStartPost").map(String::as_str));
        ensure!(
            command_property(start_property, &launcher, "serve")
                && start_post.is_some()
                && command_property(get("ExecStop")?, &launcher, "stop"),
            "unsupported service launcher commands"
        );
        trusted_launcher(&launcher)?;
        let launcher_bytes =
            read_checked(&launcher, 65536).context("reading service launcher identity")?;
        let fragment = absolute(get("FragmentPath")?.to_owned())?;
        let fragment_bytes =
            read_checked(&fragment, 65536).context("reading current service fragment")?;
        let group = cgroup::Group::open(path.to_str().context("nonUTF8 cgroup")?)
            .context("pinning current kernel service cgroup")?;
        let policy: BTreeMap<_, _> = [
            "Id",
            "KillMode",
            "Restart",
            "Type",
            "Delegate",
            "DelegateSubgroup",
            "FragmentPath",
            "ExecStart",
            "ExecStartPre",
            "ExecStartPost",
            "ExecStop",
            "ExecStopPost",
            "ExecCondition",
            "ExecReload",
        ]
        .into_iter()
        .map(|key| {
            // systemctl includes invocation-dependent PID/timestamps in Exec*
            // values. Pin the already-validated command, never those outcomes.
            let value = match key {
                "ExecStart" => format!("{} serve", launcher.display()),
                "ExecStartPost" => start_post.clone().unwrap_or_default(),
                "ExecStop" => format!("{} stop", launcher.display()),
                _ => get(key)?.to_owned(),
            };
            Ok((key.to_owned(), value))
        })
        .collect::<Result<_>>()?;
        let owner = json!({"unit":unit,"invocation":invocation,"manager":{"pid":pid,"starttime":start},"cgroup":path,"store":store.service_identity()?,"directory":directory,"policy":policy,"launcher":launcher,"installed":{"fragment_bytes":String::from_utf8(fragment_bytes)?,"launcher_bytes":String::from_utf8(launcher_bytes)?}});
        // Without ExecStartPost (decision `manager/service-contract-no-execstartpost`) no unit command runs while the
        // manager starts: any control process is unknown.
        ensure!(get("ControlPID")? == "0", "unknown service control helper");
        Ok(Self {
            owner,
            scope: group,
        })
    }
}
fn validate_execstop_identity(
    owner: &Value,
    state: &BTreeMap<String, String>,
    peer: (u32, u32),
    uid: u32,
) -> Result<()> {
    let manager = lifetime(&owner["manager"])?;
    ensure!(
        peer.1 == uid
            && peer.0 != manager.pid
            && peer.0 != 0
            && state.get("InvocationID").map(String::as_str) == owner["invocation"].as_str()
            && state.get("MainPID").and_then(|pid| pid.parse::<u32>().ok()) == Some(manager.pid)
            && state
                .get("ControlPID")
                .and_then(|pid| pid.parse::<u32>().ok())
                == Some(peer.0)
            && state.get("ActiveState").map(String::as_str) == Some("deactivating")
            && state.get("SubState").map(String::as_str) == Some("stop"),
        "Shared quiesce requires the actual current service ExecStop peer"
    );
    Ok(())
}

/// What differs between the installed files the epoch saw at start and
/// those on disk at ExecStop (decision `packaging/shared-execstop-unit-attestation`): diagnostics only. `None` when
/// nothing changed. With NeedDaemonReload=yes systemd still runs the loaded
/// (old) unit definition, which is what the stop was attested against.
fn installed_drift(
    installed: &Value,
    launcher_text: &str,
    fragment_text: Option<&str>,
    need_reload: Option<&str>,
) -> Option<String> {
    let mut changed = Vec::new();
    if installed["launcher_bytes"].as_str() != Some(launcher_text) {
        changed.push("launcher text");
    }
    if fragment_text.is_none() || installed["fragment_bytes"].as_str() != fragment_text {
        changed.push("unit file");
    }
    let reload = need_reload == Some("yes");
    (!changed.is_empty() || reload).then(|| {
        format!(
            "installed files changed since start ({}); NeedDaemonReload={}; attested by the loaded unit properties and the trusted launcher",
            if changed.is_empty() { "none".to_owned() } else { changed.join(", ") },
            need_reload.unwrap_or("unknown")
        )
    })
}

/// Whether the launcher text names `path` as a whole word: delimited by
/// the start or end of the text, whitespace, a quote, `=` or `;`.
fn launcher_names(text: &str, path: &str) -> bool {
    let delimiter = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '=' | ';');
    !path.is_empty()
        && text.match_indices(path).any(|(at, _)| {
            text[..at].chars().next_back().is_none_or(delimiter)
                && text[at + path.len()..].chars().next().is_none_or(delimiter)
        })
}

/// The Shared ExecStop client (decision `packaging/dead-epoch-file-change-not-recovery`). It is the engine the attested
/// launcher names, not necessarily the inode the running manager was started
/// from: a package upgrade renames a new engine over the old one while the
/// manager runs, and the next `stop` runs the new file. Accepted when its
/// `argv[0]` is an absolute normal path that the launcher text (or the
/// ExecStop path itself) names, that path is a protected file by the
/// trusted-executable rules (owned by this user or root, no group/other write
/// on the file or any directory, `TrustedExecutable::verify_owned`), the
/// client process executes exactly that file (same device and inode), and the
/// command is exactly `manager quiesce --state-dir <Store directory>`. Peer,
/// PID, unit and ControlPID checks stay with the caller.
fn quiesce_client(
    launcher: &Path,
    launcher_text: &str,
    directory: &str,
    args: &[&[u8]],
    client: &fs::Metadata,
    uid: u32,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    ensure!(
        args.len() == 5
            && args[1] == b"manager"
            && args[2] == b"quiesce"
            && args[3] == b"--state-dir"
            && args[4] == directory.as_bytes(),
        "ExecStop client is not the exact supported quiesce command"
    );
    let path = std::str::from_utf8(args[0])
        .ok()
        .and_then(|path| absolute(path.to_owned()).ok())
        .context("ExecStop client path is not absolute and normal")?;
    let text = path.to_str().context("ExecStop client path is not UTF-8")?;
    ensure!(
        path == launcher || launcher_names(launcher_text, text),
        "ExecStop client is not the engine the service launcher names"
    );
    let trusted =
        TrustedExecutable::verify_owned(Path::new(std::ffi::OsStr::from_bytes(args[0])), uid)
            .context("ExecStop client is not a protected file of this user or root")?;
    let named = fs::metadata(trusted.target()).context("reading ExecStop client executable")?;
    ensure!(
        (client.dev(), client.ino()) == (named.dev(), named.ino()),
        "ExecStop client does not execute the file its path names"
    );
    Ok(())
}

impl Epoch {
    pub(crate) fn authorize_shared_execstop(
        &self,
        store: &Store,
        stream: &UnixStream,
    ) -> Result<()> {
        let deadline = Instant::now() + supervisor::UNIT_QUERY_WAIT;
        self.execstop_coverage()?;
        let owner = self.owner.as_ref().context("the service is not attested")?;
        ensure!(
            owner["store"] == json!(store.service_identity()?),
            "ExecStop Store writer identity changed"
        );
        let unit = owner["unit"]
            .as_str()
            .context("missing current service unit")?;
        let mut state = supervisor::unit_properties(unit, deadline)
            .context("querying current ExecStop service")?;
        normalize_optional_hooks(&mut state)?;
        let peer = crate::control_transport::peer_credentials(stream)?;
        let uid = rustix::process::geteuid().as_raw();
        validate_execstop_identity(
            owner,
            &state,
            (peer.pid.as_raw_pid() as u32, peer.uid.as_raw()),
            uid,
        )?;
        let pinned = PinnedProcess::pin(peer.pid)?.context("ExecStop peer missing")?;
        let peer_pid = peer.pid.as_raw_pid() as u32;
        let manager = lifetime(&owner["manager"])?;
        ensure!(
            manager.pid == std::process::id()
                && process(manager.pid)?.is_some_and(|identity| identity.1 == manager.starttime),
            "ExecStop manager lifetime changed"
        );
        let launcher = absolute(
            owner["launcher"]
                .as_str()
                .context("missing launcher")?
                .to_owned(),
        )?;
        for (key, expected) in owner["policy"]
            .as_object()
            .context("missing attested service policy")?
        {
            // An update may have replaced it while the service ran ([`same_policy`]).
            if key == "Type" {
                continue;
            }
            if key == "ExecStartPost" {
                let observed = start_post_policy(state.get(key).map(String::as_str));
                ensure!(
                    observed.is_some() && observed.as_deref() == expected.as_str(),
                    "ExecStop service policy changed: {key}"
                );
                continue;
            }
            let observed = state
                .get(key)
                .with_context(|| format!("missing ExecStop property {key}"))?;
            let valid = match key.as_str() {
                "ExecStart" => command_property(observed, &launcher, "serve"),
                "ExecStop" => command_property(observed, &launcher, "stop"),
                _ => expected.as_str() == Some(observed.as_str()),
            };
            ensure!(valid, "ExecStop service policy changed: {key}");
        }
        ensure!(
            state.get("ControlGroup").map(String::as_str) == owner["cgroup"].as_str(),
            "ExecStop service cgroup changed"
        );
        // Decision `packaging/shared-execstop-unit-attestation`: the unit is attested by the properties systemd has
        // loaded (the policy loop above: Exec*, Delegate, Restart, KillMode,
        // FragmentPath), which is what it executes with every drop-in
        // applied, also with NeedDaemonReload=yes; the launcher by the trust rules, read now.
        // Their file bytes are identity for diagnostics, never a refusal.
        trusted_launcher(&launcher)?;
        let launcher_text = String::from_utf8(read_checked(&launcher, 65536)?)
            .context("service launcher is not UTF-8")?;
        let fragment_text = owner["policy"]["FragmentPath"]
            .as_str()
            .and_then(|path| absolute(path.to_owned()).ok())
            .and_then(|path| read_checked(&path, 65536).ok())
            .and_then(|bytes| String::from_utf8(bytes).ok());
        if let Some(drift) = installed_drift(
            &owner["installed"],
            &launcher_text,
            fragment_text.as_deref(),
            state.get("NeedDaemonReload").map(String::as_str),
        ) {
            eprintln!("manager: Shared ExecStop: {drift}");
        }
        let client = pinned.executable()?;
        let argv = pinned.command_line()?;
        let args: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        quiesce_client(
            &launcher,
            &launcher_text,
            owner["directory"]
                .as_str()
                .context("missing Store directory")?,
            &args,
            &client,
            uid,
        )?;
        ensure!(pinned.unchanged()?, "ExecStop peer lifetime changed");
        validate_execstop_identity(
            owner,
            &supervisor::unit_properties(unit, deadline)?,
            (peer_pid, uid),
            uid,
        )
    }
    /// The epoch half of the Shared ExecStop attestation: the epoch still
    /// covers every launch of this service and the unit delegates the
    /// manager subgroup. A refusal names a kebab-case code (decision `shared/epoch-covers-video`).
    pub(crate) fn execstop_coverage(&self) -> Result<()> {
        let refuse = |code: &str, reason: &str| {
            anyhow::anyhow!("Shared ExecStop service attestation unavailable: {code}: {reason}")
        };
        if let Coverage::Lost { code, reason } = &self.coverage {
            return Err(refuse(code, reason));
        }
        if !self.delegated() {
            return Err(refuse(
                "unsupported-undelegated-service",
                "the unit does not delegate the manager subgroup",
            ));
        }
        Ok(())
    }
    fn delegated(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| {
            owner["policy"]["Delegate"] == "yes" && owner["policy"]["DelegateSubgroup"] == "manager"
        })
    }
    /// The manager runs as a service whose process area it could look through.
    pub(crate) fn attested(&self) -> bool {
        self.owner.is_some()
    }
    pub(crate) fn status(&self) -> Value {
        let (coverage, reason) = match &self.coverage {
            Coverage::Whole => (COVERAGE, None),
            Coverage::Lost { code, reason } => (*code, Some(reason)),
        };
        json!({"automatic_supported":reason.is_none(),"coverage":coverage,"unsupported_reason":reason})
    }
    /// `generation_scoped`: the launch's generation holds its own scope, which
    /// proves the generation's end (the root's for Scene/Video, the browser's
    /// for Web).
    pub(crate) fn admit(
        &mut self,
        assignment: &Assignment,
        message: &Value,
        generation_scoped: bool,
    ) -> Result<Admission> {
        if matches!(self.coverage, Coverage::Lost { .. }) {
            return Ok(Admission::Unsupported);
        }
        let config = RuntimeConfig::parse_plan(&serde_json::to_vec(&message["config"])?)?;
        let contained = match &config {
            RuntimeConfig::Independent(_) => true,
            RuntimeConfig::Shared(config) => {
                let plan = config.plan()?;
                self.delegated()
                    && plan.groups.len() == 1
                    && plan.independent.is_empty()
                    && generation_scoped
                    && message["shared_group"].as_str() == Some(plan.groups[0].id.as_str())
            }
        };
        let kind = crate::project_selection::resolve(&assignment.project, &assignment.dependencies)
            .ok()
            .map(|project| project.project().kind());
        // Web: an independent launch, or one group whose generation holds its
        // browser scope (decision `shared/web-groups`), under delegation.
        if contained && kind == Some(wlr_content::ProjectKind::Web) && self.delegated() {
            return Ok(Admission::Web);
        }
        Ok(self.admit_class(contained, kind))
    }
    /// Admits a Scene or Video launch inside the service scope; anything else
    /// ends the epoch's coverage before the launch, with a code and
    /// reason (decision `shared/epoch-covers-video`). Coverage never returns within the epoch.
    fn admit_class(
        &mut self,
        contained: bool,
        kind: Option<wlr_content::ProjectKind>,
    ) -> Admission {
        if matches!(self.coverage, Coverage::Lost { .. }) {
            return Admission::Unsupported;
        }
        let (code, reason) = match kind {
            Some(kind) if contained && contained_kind(Some(kind)) => {
                return Admission::Contained(kind);
            }
            _ if !contained => (
                UNCONTAINED_LAUNCH,
                String::from(
                    "a Shared launch outside one delegated group scope (no delegation, fence or matching group)",
                ),
            ),
            Some(kind) => (
                UNSUPPORTED_BACKEND,
                format!("{kind:?} wallpapers have no contained service launch path"),
            ),
            None => (
                UNSUPPORTED_BACKEND,
                String::from("the project kind could not be resolved"),
            ),
        };
        self.coverage = Coverage::Lost { code, reason };
        Admission::Unsupported
    }
}

/// Decides which saved-enabled outputs start: those of a Store whose desired
/// state is the requested one. Without such a Store (a first start) every
/// requested assignment is applied (decisions
/// `manager/startup-replay-skips-user-stopped` and `manager/serve-starts-saved-intent`).
pub(crate) fn saved_intent_decision(saved: Option<&Value>, requested: &Value) -> StartupApply {
    let Some(saved) = saved else {
        return StartupApply::Ordinary;
    };
    (|| -> Result<StartupApply> {
        let saved = crate::config::recovery_state(&serde_json::to_vec(saved)?)?;
        let desired = RuntimeConfig::parse_saved(&serde_json::to_vec(&saved["desired"])?)?;
        let requested = RuntimeConfig::parse_saved(&serde_json::to_vec(requested)?)?;
        ensure!(
            desired.encode()? == requested.encode()?,
            "saved desired state differs from the request"
        );
        let enabled: BTreeSet<&str> = saved["enabled"]
            .as_array()
            .context("missing enabled")?
            .iter()
            .map(|value| value.as_str().context("invalid enabled member"))
            .collect::<Result<_>>()?;
        let all: BTreeSet<&str> = desired
            .assignments()
            .iter()
            .map(|assignment| assignment.output.as_str())
            .collect();
        Ok(if enabled.is_empty() {
            StartupApply::Hold
        } else if enabled == all {
            StartupApply::Ordinary
        } else {
            StartupApply::Subset(enabled.into_iter().map(str::to_owned).collect())
        })
    })()
    .unwrap_or(StartupApply::Ordinary)
}

/// Attests the service this manager runs as. Returns its process area too:
/// whoever else is in it was there before this manager.
pub(crate) fn bootstrap(store: &Store, directory: &Path) -> (Epoch, Option<cgroup::Group>) {
    attested(Current::probe(store, directory))
}

fn attested(current: Result<Current>) -> (Epoch, Option<cgroup::Group>) {
    match current {
        Ok(current) => (
            Epoch {
                owner: Some(current.owner),
                coverage: Coverage::Whole,
            },
            Some(current.scope),
        ),
        Err(error) => (
            Epoch {
                owner: None,
                coverage: Coverage::Lost {
                    code: "unsupported-service",
                    reason: bounded(&error),
                },
            },
            None,
        ),
    }
}

/// Injected owner facts for tests; never a kernel or systemd observation.
#[cfg(all(test, target_os = "linux"))]
impl Current {
    fn synthetic(store: &Store, directory: &Path, pid: u32) -> Self {
        Current {
            owner: json!({"unit":"fixture.service","invocation":format!("{pid:032x}"),"manager":{"pid":pid,"starttime":u64::from(pid)},"cgroup":"/user.slice/user-1000.slice/user@1000.service/app.slice/fixture.service","store":store.service_identity().expect("test Store identity"),"directory":directory,"policy":{"KillMode":"control-group","Restart":"no","ExecStart":"/fixture/launcher serve","Delegate":"yes","DelegateSubgroup":"manager"},"launcher":"/fixture/launcher","installed":{"fragment_bytes":"synthetic fixed fragment","launcher_bytes":"synthetic fixed launcher"}}),
            scope: cgroup::Group::fixture(
                File::open(directory.parent().expect("test Store parent"))
                    .expect("test Store parent"),
                directory
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("test Store directory name"),
            )
            .expect("test Store directory"),
        }
    }
}

/// Supported delegated epoch from synthetic owner facts, for manager-level
/// tests that need an attested service without a real unit.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn synthetic_bootstrap(store: &Store, directory: &Path, pid: u32) -> Epoch {
    attested(Ok(Current::synthetic(store, directory, pid))).0
}

#[cfg(test)]
#[path = "../tests/manager/service_epoch.rs"]
mod tests;
