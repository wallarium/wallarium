use super::*;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "linux")]
static NEXT: AtomicU64 = AtomicU64::new(0);

/// A fake `/sys/class/power_supply` in a private temporary directory.
#[cfg(target_os = "linux")]
struct Sysfs(PathBuf);

#[cfg(target_os = "linux")]
impl Sysfs {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-power-supply-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn supply(&self, name: &str, attributes: &[(&str, &str)]) -> &Self {
        let supply = self.0.join(name);
        fs::create_dir_all(&supply).unwrap();
        for (attribute, value) in attributes {
            // sysfs values end with a newline.
            fs::write(supply.join(attribute), format!("{value}\n")).unwrap();
        }
        self
    }
    fn set(&self, name: &str, attribute: &str, value: &str) {
        fs::write(self.0.join(name).join(attribute), format!("{value}\n")).unwrap();
    }
    /// The supplies of the development laptop: `AC0`, `BAT0` and two UCSI
    /// USB-C sources.
    fn laptop() -> Self {
        let sysfs = Self::new();
        sysfs
            .supply("AC0", &[("type", "Mains"), ("online", "1")])
            .supply(
                "BAT0",
                &[("type", "Battery"), ("present", "1"), ("status", "Full")],
            )
            .supply(
                "ucsi-source-psy-USBC000:001",
                &[("type", "USB"), ("scope", "System"), ("online", "0")],
            )
            .supply(
                "ucsi-source-psy-USBC000:002",
                &[("type", "USB"), ("scope", "System"), ("online", "0")],
            );
        sysfs
    }
    fn read(&self) -> Power {
        read(&self.0).unwrap()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Sysfs {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_any_online_adapter_is_external_power() {
    let sysfs = Sysfs::laptop();
    assert_eq!(sysfs.read(), Power::External, "AC0 online");
    sysfs.set("AC0", "online", "0");
    assert_eq!(sysfs.read(), Power::Battery, "every adapter offline");
    sysfs.set("ucsi-source-psy-USBC000:002", "online", "1");
    assert_eq!(sysfs.read(), Power::External, "USB-C PD alone powers it");
    // USB supplies report 2 for an online programmable source.
    sysfs.set("ucsi-source-psy-USBC000:002", "online", "2");
    assert_eq!(sysfs.read(), Power::External);
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_without_a_system_battery_is_a_desktop() {
    let sysfs = Sysfs::new();
    assert_eq!(sysfs.read(), Power::NoBattery, "empty class");
    sysfs
        .supply("AC", &[("type", "Mains"), ("online", "0")])
        // A wireless mouse battery powers the mouse, not the machine.
        .supply(
            "hidpp_battery_0",
            &[
                ("type", "Battery"),
                ("scope", "Device"),
                ("status", "Discharging"),
            ],
        )
        // An empty battery slot.
        .supply("BAT1", &[("type", "Battery"), ("present", "0")]);
    assert_eq!(sysfs.read(), Power::NoBattery);
    assert!(!Power::NoBattery.on_battery());
    let missing = Sysfs::new();
    assert_eq!(
        read(&missing.0.join("absent")).unwrap(),
        Power::NoBattery,
        "no power_supply class at all"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_device_scoped_adapters_and_battery_status_fallback() {
    let sysfs = Sysfs::new();
    sysfs
        .supply("BAT0", &[("type", "Battery"), ("status", "Charging")])
        // A phone charging from the laptop is online but powers the phone.
        .supply(
            "phone-usb",
            &[("type", "USB"), ("scope", "Device"), ("online", "1")],
        );
    // No system adapter at all: the battery status decides.
    assert_eq!(sysfs.read(), Power::External);
    sysfs.set("BAT0", "status", "Discharging");
    assert_eq!(sysfs.read(), Power::Battery);
    // Unreadable or odd attributes count as absent, not as an error.
    sysfs.supply("weird", &[("online", "1")]);
    assert_eq!(sysfs.read(), Power::Battery);
}

#[test]
fn power_supply_uevent_filter_matches_only_the_subsystem_field() {
    assert!(is_power_supply(
        b"change@/devices/LNXSYSTM:00/ACPI0003:00/power_supply/AC0\0ACTION=change\0SUBSYSTEM=power_supply\0POWER_SUPPLY_ONLINE=0\0SEQNUM=1"
    ));
    assert!(!is_power_supply(
        b"add@/devices/pci0000:00/usb1\0ACTION=add\0SUBSYSTEM=usb\0SEQNUM=2"
    ));
    // The header is a path, never a field; truncation and junk do not match.
    assert!(!is_power_supply(b"SUBSYSTEM=power_supply"));
    assert!(!is_power_supply(b"change@/x\0SUBSYSTEM=power_sup"));
    assert!(!is_power_supply(b""));
}

/// A uevent exactly as `kobject_uevent_env` builds it.
#[cfg(target_os = "linux")]
fn kernel_uevent(action: &str, devpath: &str, subsystem: &str, extra: &[&str]) -> Vec<u8> {
    let mut message =
        format!("{action}@{devpath}\0ACTION={action}\0DEVPATH={devpath}\0SUBSYSTEM={subsystem}\0");
    for field in extra {
        message.push_str(field);
        message.push('\0');
    }
    message.push_str("SEQNUM=4242\0");
    message.into_bytes()
}

/// A datagram socket pair whose receiving end carries the uevent filter: the
/// kernel runs the very program the monitor attaches (AF_UNIX applies
/// `sk_filter` of the receiver on send and silently drops rejected datagrams).
#[cfg(target_os = "linux")]
struct Filtered {
    send: std::os::unix::net::UnixDatagram,
    receive: std::os::unix::net::UnixDatagram,
}

#[cfg(target_os = "linux")]
impl Filtered {
    fn new() -> Self {
        let (send, receive) = std::os::unix::net::UnixDatagram::pair().unwrap();
        attach_filter(&receive, &uevent_filter()).unwrap();
        receive.set_nonblocking(true).unwrap();
        Self { send, receive }
    }
    /// Whether `message` passes the kernel filter.
    fn passes(&self, message: &[u8]) -> bool {
        self.send.send(message).unwrap();
        let mut buffer = vec![0u8; UEVENT_BUFFER];
        match self.receive.recv(&mut buffer) {
            Ok(written) => {
                assert_eq!(&buffer[..written], message, "accepted whole");
                // Exactly one datagram per send.
                assert!(self.receive.recv(&mut buffer).is_err());
                true
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => false,
            Err(error) => panic!("{error}"),
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_kernel_filter_passes_power_supply_and_drops_the_rest() {
    let filter = Filtered::new();
    // Devices of the development laptop and a wireless mouse.
    let supplies = [
        "/devices/pci0000:00/0000:00:1f.0/PNP0C09:01/ACPI0003:00/power_supply/AC0",
        "/devices/LNXSYSTM:00/LNXSYBUS:00/PNP0A08:00/device:00/PNP0C09:01/PNP0C0A:03/power_supply/BAT0",
        "/devices/platform/USBC000:00/power_supply/ucsi-source-psy-USBC000:001",
        "/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.2/0003:046D:C52B.0003/0003:046D:4082.0004/power_supply/hidpp_battery_0",
    ];
    for devpath in supplies {
        for action in ["add", "change", "remove", "online", "offline"] {
            let message =
                kernel_uevent(action, devpath, "power_supply", &["POWER_SUPPLY_ONLINE=0"]);
            assert!(filter.passes(&message), "{action}@{devpath}");
        }
    }
    let foreign = [
        // A child of a battery is another subsystem.
        kernel_uevent(
            "change",
            "/devices/LNXSYSTM:00/LNXSYBUS:00/PNP0A08:00/device:00/PNP0C09:01/PNP0C0A:03/power_supply/BAT0/hwmon3",
            "hwmon",
            &[],
        ),
        kernel_uevent(
            "add",
            "/devices/pci0000:00/usb1/1-1",
            "usb",
            &["DEVTYPE=usb_device"],
        ),
        kernel_uevent(
            "change",
            "/devices/virtual/net/wlan0",
            "net",
            &["INTERFACE=wlan0"],
        ),
        // Only the whole name matches.
        kernel_uevent(
            "change",
            "/devices/x/power_supply/AC0",
            "power_supply_x",
            &[],
        ),
        kernel_uevent("change", "/devices/x/power_supply/AC0", "power_suppl", &[]),
        kernel_uevent("change", "/devices/x", "POWER_SUPPLY", &[]),
        // The field elsewhere is not the subsystem.
        kernel_uevent("change", "/devices/x", "usb", &["SUBSYSTEM=power_supply"]),
        // Not uevents at all.
        b"SUBSYSTEM=power_supply".to_vec(),
        b"change@/x\0SUBSYSTEM=power_supply\0".to_vec(),
        b"\0".to_vec(),
        Vec::new(),
    ];
    for message in &foreign {
        assert!(
            !filter.passes(message),
            "{:?}",
            String::from_utf8_lossy(message)
        );
    }
    // The user-space check takes the field anywhere; the kernel only ever
    // writes it fourth, which is where the filter looks.
    assert!(is_power_supply(&foreign[6]));
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_kernel_filter_leaves_long_headers_to_user_space() {
    let filter = Filtered::new();
    let limit = usize::try_from(FILTER_HEADER).unwrap();
    // `change@` + devpath + NUL is the header.
    let devpath = |header: usize| format!("/{}", "d".repeat(header - "change@/".len() - 1));
    for header in [limit - 1, limit] {
        let path = devpath(header);
        assert!(filter.passes(&kernel_uevent("change", &path, "power_supply", &[])));
        assert!(
            !filter.passes(&kernel_uevent("change", &path, "usb", &[])),
            "decided at {header}"
        );
    }
    for header in [limit + 1, 4000] {
        let path = devpath(header);
        assert!(filter.passes(&kernel_uevent("change", &path, "power_supply", &[])));
        // Undecided, passed on; the user-space check still rejects it.
        let usb = kernel_uevent("change", &path, "usb", &[]);
        assert!(filter.passes(&usb), "undecided at {header}");
        assert!(!is_power_supply(&usb));
    }
}

/// Differential: on kernel-shaped uevents the kernel filter agrees with the
/// user-space check (it may only add undecided long headers).
#[cfg(target_os = "linux")]
#[test]
fn power_supply_kernel_filter_agrees_with_the_user_space_check() {
    let filter = Filtered::new();
    let actions = [
        "add", "remove", "change", "move", "online", "offline", "bind", "unbind",
    ];
    let subsystems = [
        "power_supply",
        "usb",
        "hwmon",
        "power_supply_x",
        "pci",
        "p",
        "net",
        "power_suppl",
    ];
    let alphabet = b"abcdefghijklmnopqrstuvwxyz0123456789:._-/ABC@=";
    // xorshift64*: deterministic, no dependency.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |bound: usize| {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        usize::try_from(state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33).unwrap() % bound
    };
    let (mut passed, mut decided) = (0, 0);
    for _ in 0..3000 {
        let action = actions[next(actions.len())];
        let length = 1 + next(300);
        let devpath: String = std::iter::once('/')
            .chain((0..length).map(|_| char::from(alphabet[next(alphabet.len())])))
            .collect();
        let subsystem = subsystems[next(subsystems.len())];
        let message = kernel_uevent(action, &devpath, subsystem, &["DRIVER=x"]);
        let header = action.len() + 1 + devpath.len() + 1;
        let kernel = filter.passes(&message);
        let user = is_power_supply(&message);
        if header <= usize::try_from(FILTER_HEADER).unwrap() {
            decided += 1;
            assert_eq!(kernel, user, "{:?}", String::from_utf8_lossy(&message));
        } else {
            assert!(kernel, "undecided headers pass");
        }
        passed += usize::from(kernel);
    }
    assert!(
        decided > 1000 && passed > 100,
        "decided {decided}, passed {passed}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_attach_filter_reports_a_rejected_program() {
    let (_send, receive) = std::os::unix::net::UnixDatagram::pair().unwrap();
    // The kernel refuses an empty program and one that does not end in `ret`.
    let error = attach_filter(&receive, &[]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    let mut truncated = uevent_filter();
    truncated.truncate(10);
    assert!(attach_filter(&receive, &truncated).is_err());
    // Too long for `sock_fprog.len`: refused before the system call.
    let huge = vec![uevent_filter()[0]; usize::from(u16::MAX) + 1];
    assert_eq!(
        attach_filter(&receive, &huge).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    // The real program stays within the classic BPF limit.
    assert!(uevent_filter().len() <= usize::try_from(libc::BPF_MAXINSNS).unwrap());
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_uevent_socket_carries_the_kernel_filter() {
    // A sandbox may refuse netlink; where the socket opens, the filter is on.
    if let Ok((_socket, filtered)) = uevent_socket() {
        assert!(filtered);
    }
}

#[cfg(target_os = "linux")]
fn wait_for(monitor: &Monitor, power: Power) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = monitor.snapshot();
        if snapshot.power == Some(power) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "still {snapshot:?}, want {power:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_monitor_follows_external_battery_external() {
    let sysfs = Sysfs::laptop();
    let monitor = Monitor::spawn(sysfs.0.clone(), false, Duration::from_millis(10), None).unwrap();
    let first = wait_for(&monitor, Power::External);
    assert_eq!(first.watch, "polling");
    assert_eq!(first.on_battery(), Some(false));
    sysfs.set("AC0", "online", "0");
    let unplugged = wait_for(&monitor, Power::Battery);
    assert_eq!(unplugged.on_battery(), Some(true));
    assert!(unplugged.revision > first.revision);
    sysfs.set("ucsi-source-psy-USBC000:001", "online", "1");
    let replugged = wait_for(&monitor, Power::External);
    assert!(replugged.revision > unplugged.revision);
    let begin = Instant::now();
    drop(monitor);
    assert!(
        begin.elapsed() < Duration::from_secs(1),
        "Stop wakes the poll"
    );
}

/// With a live uevent socket the thread re-reads sysfs only on a uevent;
/// the 30 s poll is the fallback without one.
#[test]
fn power_supply_polls_only_without_a_uevent_socket() {
    assert_eq!(reread_interval(true, POLL), None);
    assert_eq!(reread_interval(false, POLL), Some(POLL));
}

#[cfg(target_os = "linux")]
#[test]
fn power_supply_monitor_stop_interrupts_the_long_wait() {
    let sysfs = Sysfs::laptop();
    // The uevent socket may be unavailable in a sandbox: either way the
    // thread then sleeps until a uevent or for 30 s, and stop must not wait for it.
    let monitor = Monitor::spawn(sysfs.0.clone(), true, POLL, None).unwrap();
    let snapshot = wait_for(&monitor, Power::External);
    assert!(matches!(snapshot.watch, "uevent" | "polling"));
    assert_ne!(snapshot.watch, "uevent-unfiltered");
    let begin = Instant::now();
    drop(monitor);
    assert!(begin.elapsed() < Duration::from_secs(1));
}

/// Voluntary context switches of this process's thread named `name`: each is
/// one sleep of the thread, so the difference over a window counts wake-ups.
#[cfg(target_os = "linux")]
fn voluntary_switches(name: &str) -> Option<u64> {
    for task in fs::read_dir("/proc/self/task").ok()? {
        let task = task.ok()?.path();
        if fs::read_to_string(task.join("comm")).ok()?.trim() != name {
            continue;
        }
        let status = fs::read_to_string(task.join("status")).ok()?;
        return status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
            .and_then(|value| value.trim().parse().ok());
    }
    None
}

/// Live measurement: `WLR_LIVE_UEVENT_SECS=30` runs the real monitor on the
/// real `/sys/class/power_supply` with the kernel uevent socket and counts
/// how often its thread wakes, next to an unfiltered reference socket that
/// counts every kernel uevent (and the `power_supply` ones) in the same window.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "live: real kernel uevents and sysfs for WLR_LIVE_UEVENT_SECS seconds"]
fn power_supply_live_thread_wakeups() {
    let seconds: u64 = std::env::var("WLR_LIVE_UEVENT_SECS")
        .expect("WLR_LIVE_UEVENT_SECS")
        .parse()
        .unwrap();
    // The reference socket is the old, unfiltered one.
    let reference = rustix::net::socket_with(
        AddressFamily::NETLINK,
        SocketType::DGRAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        Some(KOBJECT_UEVENT),
    )
    .unwrap();
    rustix::net::bind(&reference, &SocketAddrNetlink::new(0, 1)).unwrap();
    let monitor = Monitor::spawn(PathBuf::from(SYSFS), true, POLL, None).unwrap();
    let snapshot = wait_for_watch(&monitor);
    // Let the first read finish and the thread go to sleep.
    thread::sleep(Duration::from_millis(200));
    let before = voluntary_switches("power-supply").unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let (mut all, mut supplies) = (0u64, 0u64);
    let mut buffer = vec![0u8; UEVENT_BUFFER];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let mut fds = [PollFd::new(&reference, PollFlags::IN)];
        let timeout = Timespec::try_from(left).unwrap();
        if rustix::event::poll(&mut fds, Some(&timeout)).unwrap() == 0 {
            break;
        }
        while let Ok((written, _)) =
            rustix::net::recv(&reference, &mut buffer[..], RecvFlags::DONTWAIT)
        {
            all += 1;
            supplies += u64::from(is_power_supply(&buffer[..written]));
        }
    }
    let after = voluntary_switches("power-supply").unwrap();
    drop(monitor);
    println!(
        "live {seconds} s: watch={} thread wake-ups={} \
         kernel uevents={all} power_supply={supplies}",
        snapshot.watch,
        after - before,
    );
}

#[cfg(target_os = "linux")]
fn wait_for_watch(monitor: &Monitor) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = monitor.snapshot();
        if snapshot.watch != "starting" {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "monitor never started");
        thread::sleep(Duration::from_millis(5));
    }
}
