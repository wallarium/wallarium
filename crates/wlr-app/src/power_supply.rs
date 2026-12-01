//! Whether the machine runs on battery, from `/sys/class/power_supply`.
//!
//! A thread re-reads sysfs whenever the kernel announces a `power_supply`
//! uevent (`NETLINK_KOBJECT_UEVENT`, kernel multicast group) and otherwise
//! sleeps. A classic BPF filter on the socket ([`uevent_filter`]) keeps
//! uevents of other subsystems in the kernel, so they do not wake the thread.
//! Polling sysfs every 30 s is only the fallback while no uevent socket works
//! (none opened, or it broke; decision `power/battery-poll-only-without-uevents`).
//! The uevent payload is only a trigger: the state always comes from sysfs, so
//! a malformed or lost message costs at most one extra or one late re-read.
//! The manager starts the thread only while the battery policy can act;
//! dropping the monitor stops and joins it.
use super::*;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::net::RecvFlags;
#[cfg(target_os = "linux")]
use rustix::net::{
    AddressFamily, SocketFlags, SocketType,
    netlink::{KOBJECT_UEVENT, SocketAddrNetlink},
};
#[cfg(target_os = "linux")]
use std::os::fd::{AsFd, AsRawFd};
use std::{
    io::ErrorKind,
    net::Shutdown,
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

pub(crate) const SYSFS: &str = "/sys/class/power_supply";
/// Re-read interval while no uevent socket works.
const POLL: Duration = Duration::from_secs(30);
/// Supplies looked at; a laptop has a handful, the rest is ignored.
const MAX_SUPPLIES: usize = 64;
/// Longest attribute value read (`type`, `online`, `status`, `scope`, `present`).
const MAX_ATTRIBUTE: u64 = 64;
/// One uevent datagram; longer ones are truncated, which is fine for a trigger.
const UEVENT_BUFFER: usize = 8192;

/// What the machine runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Power {
    /// Some external supply (mains, USB, USB-C PD) is online.
    External,
    /// A system battery and no online external supply.
    Battery,
    /// No system battery: a desktop is always on external power.
    NoBattery,
}

impl Power {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::External => "ac",
            Self::Battery => "battery",
            Self::NoBattery => "no-battery",
        }
    }
    /// The battery reason: active only on battery.
    pub(crate) fn on_battery(self) -> bool {
        self == Self::Battery
    }
}

/// Latest observation; `power: None` (unreadable sysfs) sets no reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub(crate) revision: u64,
    pub(crate) power: Option<Power>,
    /// `starting`, `uevent`, `uevent-unfiltered` (socket without the kernel
    /// filter), `polling`, `stopped` or `failed`.
    pub(crate) watch: &'static str,
}

impl Snapshot {
    pub(crate) fn on_battery(&self) -> Option<bool> {
        self.power.map(Power::on_battery)
    }
}

fn attribute(supply: &Path, name: &str) -> Option<String> {
    let mut value = String::new();
    File::open(supply.join(name))
        .ok()?
        .take(MAX_ATTRIBUTE)
        .read_to_string(&mut value)
        .ok()?;
    Some(value.trim().to_owned())
}

/// Classifies the supplies under `root` (normally [`SYSFS`]).
///
/// Supplies with `scope=Device` (mouse, headset, the battery of a phone on
/// USB) power that device, not the machine, and are skipped. Any online
/// non-battery supply (`AC0`, `ucsi-source-psy-*`, …) means external power.
/// Without such supplies at all, a discharging battery decides.
#[cfg(target_os = "linux")]
pub(crate) fn read(root: &Path) -> std::io::Result<Power> {
    let entries = match fs::read_dir(root) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Power::NoBattery),
        other => other?,
    };
    let mut battery = false;
    let mut discharging = false;
    let mut supplies = 0usize;
    let mut online = false;
    for entry in entries.take(MAX_SUPPLIES) {
        let supply = entry?.path();
        if attribute(&supply, "scope").as_deref() == Some("Device") {
            continue;
        }
        match attribute(&supply, "type").as_deref() {
            None => {}
            Some("Battery") => {
                if attribute(&supply, "present").as_deref() == Some("0") {
                    continue;
                }
                battery = true;
                discharging |= attribute(&supply, "status").as_deref() == Some("Discharging");
            }
            Some(_) => {
                // USB supplies report 2 for an online programmable source.
                if let Some(value) = attribute(&supply, "online") {
                    supplies += 1;
                    online |= !value.is_empty() && value != "0";
                }
            }
        }
    }
    Ok(if online {
        Power::External
    } else if !battery {
        Power::NoBattery
    } else if supplies > 0 || discharging {
        Power::Battery
    } else {
        Power::External
    })
}

/// No `power_supply` class off Linux: the battery is unknown, never "no
/// battery" (decision `platform/wlr-app-non-linux-seams`).
#[cfg(not(target_os = "linux"))]
pub(crate) fn read(root: &Path) -> std::io::Result<Power> {
    let _ = root;
    Err(std::io::Error::new(
        ErrorKind::Unsupported,
        "battery source is Linux sysfs only",
    ))
}

/// Whether one uevent datagram (`ACTION@DEVPATH\0KEY=VALUE\0…`) concerns a
/// power supply. Truncated or non-UTF-8 fields simply do not match.
pub(crate) fn is_power_supply(message: &[u8]) -> bool {
    message
        .split(|byte| *byte == 0)
        .skip(1)
        .any(|field| field == b"SUBSYSTEM=power_supply")
}

/// Longest uevent header (`ACTION@DEVPATH` and its NUL) the kernel filter
/// decides; a longer one reaches [`is_power_supply`] undecided. Power-supply
/// headers here are at most ~100 bytes, the longest device path 142.
pub(crate) const FILTER_HEADER: u32 = 256;
/// The field the filter looks for, with the NUL that ends it.
const SUBSYSTEM_FIELD: &[u8; 23] = b"SUBSYSTEM=power_supply\0";
/// Socket filter verdicts: keep the whole datagram, or drop it.
const ACCEPT: u32 = u32::MAX;
const REJECT: u32 = 0;

#[cfg(target_os = "linux")]
const fn instruction(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter {
    // Every classic BPF opcode fits in the low byte.
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

/// Classic BPF program that passes a kernel uevent only if it concerns a
/// power supply (or cannot be decided cheaply).
///
/// A kernel uevent is `ACTION@DEVPATH\0ACTION=…\0DEVPATH=…\0SUBSYSTEM=…\0…`:
/// `kobject_uevent_env` always adds these three keys first and in this order,
/// from the same two strings as the header (`lib/kobject_uevent.c`). With `n`
/// the header length including its NUL, `SUBSYSTEM=` starts at `2n + 15`.
/// Classic BPF has no loops, so the program unrolls the search for that NUL
/// over the first [`FILTER_HEADER`] bytes (four instructions per byte) and then
/// compares the 23 bytes `SUBSYSTEM=power_supply\0` at that offset. A header
/// without a NUL in that range is accepted: the filter may let a foreign event
/// through, never drop a power-supply one, and [`is_power_supply`] stays the
/// authority. Loads past the end of a datagram make the kernel drop it, which
/// only happens to messages too short to carry the field.
#[cfg(target_os = "linux")]
pub(crate) fn uevent_filter() -> Vec<libc::sock_filter> {
    use libc::{
        BPF_ABS, BPF_ALU, BPF_B, BPF_H, BPF_IMM, BPF_IND, BPF_JA, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_K,
        BPF_LD, BPF_LDX, BPF_LEN, BPF_RET, BPF_SUB, BPF_W, BPF_X,
    };
    let field = u32::try_from(SUBSYSTEM_FIELD.len()).expect("23 bytes");
    let mut program = Vec::with_capacity(4 * FILTER_HEADER as usize + 24);
    // The `match` block starts right after the scan and its fallback accept.
    let matched = 4 * FILTER_HEADER + 1;
    for position in 0..FILTER_HEADER {
        program.push(instruction(BPF_LD | BPF_B | BPF_ABS, 0, 0, position));
        program.push(instruction(BPF_JMP | BPF_JEQ | BPF_K, 0, 2, 0));
        program.push(instruction(
            BPF_LDX | BPF_W | BPF_IMM,
            0,
            0,
            2 * (position + 1) + 15,
        ));
        let next = 4 * position + 4;
        program.push(instruction(BPF_JMP | BPF_JA, 0, 0, matched - next));
    }
    program.push(instruction(BPF_RET | BPF_K, 0, 0, ACCEPT));
    debug_assert_eq!(program.len(), matched as usize);
    // X = field offset. Reject unless X + 23 <= len, without wrapping.
    let mut rejects = Vec::new();
    program.push(instruction(BPF_LD | BPF_W | BPF_LEN, 0, 0, 0));
    rejects.push(program.len());
    program.push(instruction(BPF_JMP | BPF_JGE | BPF_X, 0, 0, 0));
    program.push(instruction(BPF_ALU | BPF_SUB | BPF_X, 0, 0, 0));
    rejects.push(program.len());
    program.push(instruction(BPF_JMP | BPF_JGE | BPF_K, 0, 0, field));
    // Classic BPF loads are big-endian.
    let mut offset = 0usize;
    let chunks = [
        (BPF_W, 4),
        (BPF_W, 4),
        (BPF_W, 4),
        (BPF_W, 4),
        (BPF_W, 4),
        (BPF_H, 2),
        (BPF_B, 1),
    ];
    for (size, width) in chunks {
        let mut expected = 0u32;
        for byte in &SUBSYSTEM_FIELD[offset..offset + width] {
            expected = expected << 8 | u32::from(*byte);
        }
        let k = u32::try_from(offset).expect("offset within 23 bytes");
        program.push(instruction(BPF_LD | size | BPF_IND, 0, 0, k));
        rejects.push(program.len());
        program.push(instruction(BPF_JMP | BPF_JEQ | BPF_K, 0, 0, expected));
        offset += width;
    }
    debug_assert_eq!(offset, SUBSYSTEM_FIELD.len());
    program.push(instruction(BPF_RET | BPF_K, 0, 0, ACCEPT));
    let reject = program.len();
    program.push(instruction(BPF_RET | BPF_K, 0, 0, REJECT));
    for at in rejects {
        program[at].jf = u8::try_from(reject - at - 1).expect("short forward jump");
    }
    program
}

/// Attaches a classic BPF program to `socket` (`SO_ATTACH_FILTER`). The
/// kernel validates and copies the program; a rejected one is an error.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn attach_filter(
    socket: &impl AsFd,
    program: &[libc::sock_filter],
) -> std::io::Result<()> {
    let len =
        u16::try_from(program.len()).map_err(|_| std::io::Error::from(ErrorKind::InvalidInput))?;
    let fprog = libc::sock_fprog {
        len,
        filter: program.as_ptr().cast_mut(),
    };
    // SAFETY: the descriptor is borrowed and stays open for the call. `fprog`
    // points at `len` initialised `sock_filter`s that outlive the call; the
    // kernel only reads them (`copy_from_user` in `sk_attach_filter`) and
    // keeps its own copy, so the `*mut` cast is never written through. The
    // option length is exactly `sizeof(struct sock_fprog)`.
    let result = unsafe {
        libc::setsockopt(
            socket.as_fd().as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            (&raw const fprog).cast(),
            std::mem::size_of::<libc::sock_fprog>() as libc::socklen_t,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The uevent socket and whether the kernel filter is on it. A refused
/// filter (it never is on Linux >= 2.2 unless `optmem_max` is tiny) leaves
/// every uevent to the user-space check: more wake-ups, same result.
#[cfg(target_os = "linux")]
fn uevent_socket() -> std::io::Result<(OwnedFd, bool)> {
    let fd = rustix::net::socket_with(
        AddressFamily::NETLINK,
        SocketType::DGRAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        Some(KOBJECT_UEVENT),
    )?;
    // Before bind, so no unfiltered datagram is ever queued.
    let filtered = attach_filter(&fd, &uevent_filter()).is_ok();
    // Port 0: the kernel assigns one. Group 1 is the kernel's own broadcast
    // (group 2 is udev's re-broadcast, not needed).
    rustix::net::bind(&fd, &SocketAddrNetlink::new(0, 1))?;
    Ok((fd, filtered))
}

/// No kernel uevents off Linux.
#[cfg(not(target_os = "linux"))]
fn uevent_socket() -> std::io::Result<(OwnedFd, bool)> {
    Err(ErrorKind::Unsupported.into())
}

enum Wake {
    Stop,
    Timeout,
    Uevent,
}

/// How long the thread sleeps before re-reading sysfs on its own: never while
/// a uevent socket is live (every `power_supply_changed()` arrives, a lost
/// one as `ENOBUFS`), `poll` without one.
pub(crate) fn reread_interval(uevents_live: bool, poll: Duration) -> Option<Duration> {
    (!uevents_live).then_some(poll)
}

fn wait(
    stop: &UnixStream,
    uevents: Option<&OwnedFd>,
    timeout: Option<Duration>,
) -> std::io::Result<Wake> {
    let mut fds = vec![PollFd::new(stop, PollFlags::IN)];
    if let Some(uevents) = uevents {
        fds.push(PollFd::new(uevents, PollFlags::IN));
    }
    let timeout = timeout
        .map(Timespec::try_from)
        .transpose()
        .map_err(std::io::Error::other)?;
    match rustix::event::poll(&mut fds, timeout.as_ref()) {
        Err(rustix::io::Errno::INTR) => return Ok(Wake::Uevent),
        other => other?,
    };
    Ok(if !fds[0].revents().is_empty() {
        Wake::Stop
    } else if fds.get(1).is_some_and(|fd| !fd.revents().is_empty()) {
        Wake::Uevent
    } else {
        Wake::Timeout
    })
}

/// Reads every queued datagram; true when one concerns a power supply or the
/// queue overflowed (lost messages might have).
fn drain(uevents: &OwnedFd) -> std::io::Result<bool> {
    let mut buffer = vec![0u8; UEVENT_BUFFER];
    let mut relevant = false;
    loop {
        match rustix::net::recv(uevents, &mut buffer[..], RecvFlags::DONTWAIT) {
            Ok((written, _)) => relevant |= is_power_supply(&buffer[..written]),
            Err(rustix::io::Errno::AGAIN) => return Ok(relevant),
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::NOBUFS) => relevant = true,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Owns the power-supply thread; dropping it stops the thread.
pub(crate) struct Monitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<Snapshot>>,
}

impl Monitor {
    /// Watches the supplies under `root`, triggered by kernel uevents when
    /// `uevents`; `wake` is woken after every change of the snapshot.
    #[cfg(target_os = "linux")]
    pub(crate) fn start(root: PathBuf, uevents: bool, wake: std::task::Waker) -> Result<Self> {
        Self::spawn(root, uevents, POLL, Some(wake))
    }

    /// No battery source off Linux: the battery policy has nothing to watch.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn start(root: PathBuf, uevents: bool, wake: std::task::Waker) -> Result<Self> {
        let _ = (root, uevents, wake);
        anyhow::bail!("battery source is Linux sysfs only")
    }

    /// `uevents: false` or a failing socket falls back to polling `root`
    /// every `poll`.
    pub(crate) fn spawn(
        root: PathBuf,
        uevents: bool,
        poll: Duration,
        wake: Option<std::task::Waker>,
    ) -> Result<Self> {
        let (stop, read_stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(Snapshot {
            revision: 0,
            power: None,
            watch: "starting",
        }));
        let published = Arc::clone(&latest);
        let join = thread::Builder::new()
            .name("power-supply".into())
            .spawn(move || {
                let publish = |power, watch| {
                    let mut latest = published.lock().expect("power snapshot poisoned");
                    if latest.power != power || latest.watch != watch {
                        latest.revision = latest.revision.saturating_add(1);
                        latest.power = power;
                        latest.watch = watch;
                        drop(latest);
                        if let Some(wake) = &wake {
                            wake.wake_by_ref();
                        }
                    }
                };
                let (mut socket, filtered) = match uevents.then(uevent_socket) {
                    Some(Ok((socket, filtered))) => (Some(socket), filtered),
                    _ => (None, false),
                };
                loop {
                    let watch = match (&socket, filtered) {
                        (Some(_), true) => "uevent",
                        (Some(_), false) => "uevent-unfiltered",
                        (None, _) => "polling",
                    };
                    publish(read(&root).ok(), watch);
                    let interval = reread_interval(socket.is_some(), poll);
                    // Uevents for other subsystems that pass the filter (long
                    // headers, no filter) do not re-read sysfs.
                    loop {
                        match wait(&read_stop, socket.as_ref(), interval) {
                            Ok(Wake::Stop) => {
                                publish(None, "stopped");
                                return;
                            }
                            Err(_) => {
                                publish(None, "failed");
                                return;
                            }
                            Ok(Wake::Timeout) => break,
                            Ok(Wake::Uevent) => {
                                match socket.as_ref().map(drain).transpose() {
                                    Ok(Some(true) | None) => break,
                                    Ok(Some(false)) => {}
                                    // A broken socket degrades to polling.
                                    Err(_) => {
                                        socket = None;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
        })
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        *self.latest.lock().expect("power snapshot poisoned")
    }

    pub(crate) fn request_close(&mut self) -> Option<JoinHandle<()>> {
        let join = self.join.take()?;
        // The socket wakes poll. A sysfs read in progress can still hold
        // the thread in a driver until the kernel returns.
        let _ = self.stop.shutdown(Shutdown::Both);
        Some(join)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(join) = self.request_close() {
            crate::thread_stop::observer_detached(
                "power supply",
                join,
                Instant::now() + crate::thread_stop::OBSERVER_CLOSE_BOUND,
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/manager/power_supply.rs"]
mod tests;
