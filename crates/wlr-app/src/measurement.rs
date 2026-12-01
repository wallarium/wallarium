//! Optional host-owned observer. It has no rendering or shutdown authority.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use std::os::{
    linux::net::SocketAddrExt,
    unix::net::{SocketAddr, UnixDatagram},
};
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    sync::Arc,
};
#[cfg(target_os = "linux")]
use wlr_platform::MeasurementSession;
use wlr_platform::measurement::{ClockDomain, Fault, MonotonicStamp, ProbePacket, SourceIdentity};
#[cfg(target_os = "linux")]
use wlr_platform::measurement::{Control, Probe, ProbeConfig, ProbeSchedule};
use wlr_platform::{
    FactoryError, NativeTarget, PlatformError, Presenter, RunOptions, RunReport, SurfaceSize,
};

const CONFIG_LIMIT: usize = 4096;
const MEASUREMENT_EXPORT_LIMIT: usize = 4 << 20;
const LEGACY_WEB_EXPORT_LIMIT: usize = (8 << 20) + 65536;

#[derive(Clone, Copy)]
pub(crate) struct Clock(ClockDomain);

impl Clock {
    pub(crate) fn domain(self) -> ClockDomain {
        self.0
    }
    #[cfg(test)]
    pub(crate) fn synthetic(domain: ClockDomain) -> Self {
        Self(domain)
    }
    pub(crate) fn read(self) -> std::result::Result<MonotonicStamp, Fault> {
        let value = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
        let seconds = u64::try_from(value.tv_sec).map_err(|_| Fault::TimeOrder)?;
        let nanos = u64::try_from(value.tv_nsec).map_err(|_| Fault::TimeOrder)?;
        let ns = seconds
            .checked_mul(1_000_000_000)
            .and_then(|value| value.checked_add(nanos))
            .filter(|_| nanos < 1_000_000_000)
            .ok_or(Fault::TimeOrder)?;
        Ok(MonotonicStamp::from_clock_monotonic_ns(self.0, ns))
    }
}

fn read_kernel(path: &str) -> Result<String> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(CONFIG_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= CONFIG_LIMIT,
        "kernel clock identity exceeds limit"
    );
    Ok(String::from_utf8(bytes)?)
}

fn parse_domain(boot: &str, offsets: &str, dev: u64, ino: u64) -> Result<ClockDomain> {
    let boot = boot.trim_end_matches('\n');
    ensure!(boot.len() == 36, "invalid kernel boot UUID length");
    let mut boot_id = [0; 16];
    let mut digits = String::with_capacity(32);
    for (position, byte) in boot.bytes().enumerate() {
        if [8, 13, 18, 23].contains(&position) {
            ensure!(byte == b'-', "invalid kernel boot UUID separator");
        } else {
            ensure!(
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase(),
                "invalid kernel boot UUID digit"
            );
            digits.push(char::from(byte));
        }
    }
    for (slot, pair) in boot_id.iter_mut().zip(digits.as_bytes().as_chunks::<2>().0) {
        *slot = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    ensure!(
        boot_id != [0; 16] && ino != 0,
        "missing kernel clock identity"
    );
    let mut monotonic = None;
    let mut boottime = None;
    for line in offsets.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        ensure!(fields.len() == 3, "invalid time namespace offset record");
        let destination = match fields[0] {
            "monotonic" => &mut monotonic,
            "boottime" => &mut boottime,
            _ => anyhow::bail!("unknown time namespace offset record"),
        };
        ensure!(destination.is_none(), "duplicate time namespace offset");
        let seconds: i64 = fields[1].parse()?;
        let nanos: u32 = fields[2].parse()?;
        ensure!(nanos < 1_000_000_000, "invalid namespace nanoseconds");
        *destination = Some(i128::from(seconds) * 1_000_000_000 + i128::from(nanos));
    }
    Ok(ClockDomain {
        boot_id,
        namespace_dev: dev,
        namespace_ino: ino,
        monotonic_offset_ns: monotonic.context("missing monotonic offset")?,
        boottime_offset_ns: boottime.context("missing boottime offset")?,
    })
}

pub(crate) fn kernel_clock() -> Result<Clock> {
    let before = std::fs::metadata("/proc/self/ns/time")?;
    let children_before = std::fs::metadata("/proc/self/ns/time_for_children")?;
    let boot = wlr_host_env::boot_id()?;
    let offsets = read_kernel("/proc/self/timens_offsets")?;
    let after = std::fs::metadata("/proc/self/ns/time")?;
    let children_after = std::fs::metadata("/proc/self/ns/time_for_children")?;
    validate_namespaces(
        (before.dev(), before.ino()),
        (children_before.dev(), children_before.ino()),
        (after.dev(), after.ino()),
        (children_after.dev(), children_after.ino()),
    )?;
    Ok(Clock(parse_domain(
        &boot,
        &offsets,
        before.dev(),
        before.ino(),
    )?))
}

fn validate_namespaces(
    current_before: (u64, u64),
    children_before: (u64, u64),
    current_after: (u64, u64),
    children_after: (u64, u64),
) -> Result<()> {
    // /proc/self/timens_offsets exposes time_ns_for_children. It describes
    // CLOCK_MONOTONIC only when that namespace is the actual current namespace.
    ensure!(
        current_before == children_before
            && current_before == current_after
            && current_before == children_after,
        "current/children time namespaces differ or changed during setup"
    );
    Ok(())
}

pub(crate) fn domain_json(domain: ClockDomain) -> Value {
    let boot: String = domain
        .boot_id
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    json!({"boot_id_hex":boot,"namespace_dev":domain.namespace_dev,"namespace_ino":domain.namespace_ino,
        "monotonic_offset_ns":domain.monotonic_offset_ns.to_string(),"boottime_offset_ns":domain.boottime_offset_ns.to_string()})
}

#[cfg(target_os = "linux")]
fn address(value: &Value) -> Result<SocketAddr> {
    let name = value
        .as_str()
        .context("measurement socket name must be a string")?;
    ensure!(
        (16..=96).contains(&name.len())
            && name.starts_with("wlr-measure-")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "invalid explicit abstract socket name"
    );
    Ok(SocketAddr::from_abstract_name(name.as_bytes())?)
}

/// One measured run: the observer session with the Wayland backend.
#[cfg(target_os = "linux")]
struct Active {
    session: MeasurementSession,
    clock: Clock,
    binding: String,
}

#[cfg(target_os = "linux")]
impl Active {
    fn run<P: Presenter>(
        &mut self,
        options: RunOptions,
        mut factory: impl FnMut(
            Arc<NativeTarget>,
            SurfaceSize,
            Option<Clock>,
        )
            -> std::result::Result<P, FactoryError<wlr_render::RenderError>>,
    ) -> std::result::Result<RunReport, PlatformError> {
        let clock = self.clock;
        wlr_platform::run_with_measurement(
            options,
            |target, size| factory(target, size, Some(clock)),
            &mut self.session,
            &mut || clock.read(),
        )
    }

    /// Called only after run returned and all native scopes were dropped.
    fn finish(self) -> Value {
        let retired = self.clock.read().ok();
        let packet = self.session.finish(retired);
        packet_json(&packet, &self.binding, self.clock.0)
    }
}

/// Measured runs need the Wayland backend (decision `platform/measured-runs-wayland-only`): none exists here.
#[cfg(not(target_os = "linux"))]
enum Active {}

#[cfg(not(target_os = "linux"))]
impl Active {
    fn run<P: Presenter>(
        &mut self,
        options: RunOptions,
        factory: impl FnMut(
            Arc<NativeTarget>,
            SurfaceSize,
            Option<Clock>,
        ) -> std::result::Result<P, FactoryError<wlr_render::RenderError>>,
    ) -> std::result::Result<RunReport, PlatformError> {
        let _ = (options, factory);
        match *self {}
    }

    fn finish(self) -> Value {
        match self {}
    }
}

#[cfg(not(target_os = "linux"))]
fn configure(raw: &str, max_fps: u32, clock: Clock) -> Result<Active> {
    let _ = (raw, max_fps, clock);
    anyhow::bail!(
        "native measurement needs the Wayland backend (decision `platform/measured-runs-wayland-only`)"
    )
}

#[cfg(target_os = "linux")]
fn configure(raw: &str, max_fps: u32, clock: Clock) -> Result<Active> {
    ensure!(raw.len() <= CONFIG_LIMIT, "measurement config exceeds4KiB");
    let value: Value = serde_json::from_str(raw)?;
    // Requiring the exact compact/sorted serialization also rejects duplicate
    // fields and alternate escaped spellings before interpreting any setup.
    ensure!(
        serde_json::to_string(&value)? == raw,
        "measurement config must be canonical compact JSON"
    );
    let object = value
        .as_object()
        .context("measurement config must be an object")?;
    let expected = [
        "schema",
        "nonce",
        "local",
        "peer",
        "clock_domain",
        "earliest_start_ns",
        "deadline_ns",
        "max_capture_span_ns",
        "max_fps",
        "source_binding",
    ];
    ensure!(
        object.len() == expected.len() && expected.iter().all(|key| object.contains_key(*key)),
        "measurement config fields differ from schema"
    );
    ensure!(
        value["schema"].as_u64() == Some(1)
            && value["max_fps"].as_u64() == Some(u64::from(max_fps)),
        "measurement schema/cap mismatch"
    );
    ensure!(
        value["clock_domain"] == domain_json(clock.0),
        "observer kernel clock domain mismatch"
    );
    let binding = value["source_binding"]
        .as_str()
        .context("missing source binding")?;
    ensure!(
        binding.len() == 64
            && binding
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "invalid source binding SHA256"
    );
    let number = |name: &str| {
        value[name]
            .as_u64()
            .with_context(|| format!("invalid {name}"))
    };
    let config = ProbeConfig::new(
        number("nonce")?,
        ProbeSchedule {
            earliest_start: MonotonicStamp::from_clock_monotonic_ns(
                clock.0,
                number("earliest_start_ns")?,
            ),
            deadline: MonotonicStamp::from_clock_monotonic_ns(clock.0, number("deadline_ns")?),
            max_capture_span: Duration::from_nanos(number("max_capture_span_ns")?),
            max_fps,
        },
    )?;
    let probe = Probe::new(config)?;
    let local = address(&value["local"])?;
    let peer = address(&value["peer"])?;
    ensure!(
        local.as_abstract_name() != peer.as_abstract_name(),
        "control endpoints must differ"
    );
    // New dedicated socket: nonblocking flags cannot affect any product/log FD.
    let socket = UnixDatagram::bind_addr(&local)?;
    socket.connect_addr(&peer)?;
    Ok(Active {
        session: MeasurementSession::new(probe, Control::new(socket)?),
        clock,
        binding: binding.into(),
    })
}

pub(crate) struct Run {
    active: Option<Active>,
    setup_fault: Option<String>,
}

impl Run {
    pub(crate) fn from_env(max_fps: u32) -> Self {
        let Some(raw) = std::env::var_os("WLR_MEASUREMENT_CONFIG") else {
            return Self {
                active: None,
                setup_fault: None,
            };
        };
        let configured = (|| {
            configure(
                raw.to_str().context("measurement config is not UTF-8")?,
                max_fps,
                kernel_clock()?,
            )
        })();
        match configured {
            Ok(active) => Self {
                active: Some(active),
                setup_fault: None,
            },
            Err(error) => Self {
                active: None,
                setup_fault: Some(format!("{error:#}")),
            },
        }
    }
    pub(crate) fn run(
        &mut self,
        options: RunOptions,
        mut factory: impl FnMut(
            Arc<NativeTarget>,
            SurfaceSize,
        ) -> std::result::Result<
            crate::web_presenter::WebPresenter,
            FactoryError<wlr_render::RenderError>,
        >,
    ) -> std::result::Result<RunReport, PlatformError> {
        self.run_with_clock(options, |target, size, clock| {
            let presenter = factory(target, size)?;
            Ok(match clock {
                Some(clock) => presenter.with_measurement(clock),
                None => presenter,
            })
        })
    }

    /// Supplies the active observer's clock to each native surface factory.
    pub(crate) fn run_with_clock<P: Presenter>(
        &mut self,
        options: RunOptions,
        mut factory: impl FnMut(
            Arc<NativeTarget>,
            SurfaceSize,
            Option<Clock>,
        )
            -> std::result::Result<P, FactoryError<wlr_render::RenderError>>,
    ) -> std::result::Result<RunReport, PlatformError> {
        match &mut self.active {
            Some(active) => active.run(options, factory),
            None => wlr_platform::run(options, |target, size| factory(target, size, None)),
        }
    }
    pub(crate) fn finish(self) -> Option<Value> {
        if let Some(active) = self.active {
            Some(active.finish())
        } else {
            self.setup_fault.map(|fault| json!({"schema":1,"event":"native-measurement","status":"UNKNOWN","setup_fault":fault}))
        }
    }
}

fn source_json(source: SourceIdentity) -> Value {
    match source {
        SourceIdentity::Scene { session, revision } => {
            json!({"kind":"scene","session":session,"revision":revision})
        }
        SourceIdentity::Video {
            session,
            generation,
        } => json!({"kind":"video","session":session,"generation":generation}),
        SourceIdentity::Web {
            instance,
            epoch,
            viewport_generation,
            document_revision,
            property_revision,
        } => {
            json!({"kind":"web","instance":instance,"epoch":epoch,"viewport_generation":viewport_generation,"document_revision":document_revision,"property_revision":property_revision})
        }
        _ => json!({"kind":"UNKNOWN"}),
    }
}

fn packet_json(packet: &ProbePacket, binding: &str, domain: ClockDomain) -> Value {
    let endpoint = |endpoint: Option<&wlr_platform::measurement::CapturedEndpoint>| {
        endpoint.map(|value| {
        let identity = value.identity(); let native = identity.visual; let counts = value.counters();
        json!({"before_ns":value.bracket().before().ns(),"after_ns":value.bracket().after().ns(),
            "identity":{"connection_generation":native.connection_generation,"surface_generation":native.surface_generation,"geometry_revision":native.geometry_revision,
                "physical":[native.size.physical.width,native.size.physical.height],"css":native.size.css_size,"scale120":native.size.scale120,
                "renderer_generation":identity.renderer_generation,"source":source_json(identity.source)},
            "counters":{"attempts":counts.attempts,"successful_submissions":counts.successful_submissions,"source_uploads":counts.source_uploads,"updates":counts.updates}})
    })
    };
    let (start, end) = packet.endpoints();
    let loss = packet.loss();
    let quantiles = match packet.gap_quantiles() {
        Ok(Some(value)) => {
            json!({"gap_count":value.gap_count,"p50_ns":value.p50_ns,"p95_ns":value.p95_ns,"p99_ns":value.p99_ns})
        }
        Ok(None) => json!({"status":"UNKNOWN","reason":"fewer than two submissions"}),
        Err(error) => json!({"status":"UNKNOWN","reason":error.to_string()}),
    };
    json!({"schema":1,"event":"native-measurement","status":"UNVERIFIED_REQUIRE_EXTERNAL_BINDING_AND_RECEIVED_ACKS",
        "nonce":packet.nonce(),"source_binding":binding,"clock_domain":domain_json(domain),"start":endpoint(start),"end":endpoint(end),
        "submission_timestamps_ns":packet.submission_timestamps_ns(),"submission_gap_quantiles":quantiles,"ack_sends":packet.ack_sends(),
        "retired_at_ns":packet.retired_at().map(MonotonicStamp::ns),"first_fault":loss.first_fault.map(|fault| format!("{fault:?}")),"fault_count":loss.fault_count,"count_overflow":loss.count_overflow,
        "display_cadence":"UNKNOWN","first_valid_frame":"UNKNOWN","idle_wakeups":"UNKNOWN","remote_helper_endpoints":"UNKNOWN"})
}

/// Reuses the existing outer completion envelope, only after native retirement.
fn includes_measurement(value: &Value) -> bool {
    value.get("event").and_then(Value::as_str) == Some("native-measurement")
        || value
            .get("native_measurement")
            .is_some_and(|packet| !packet.is_null())
}

fn completion_bytes_at_limit(mut value: Value, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(&value)?;
    let required_json_bytes = bytes.len();
    let measurement = includes_measurement(&value);
    if bytes.len() > limit
        && value
            .get("native_measurement")
            .is_some_and(|packet| !packet.is_null())
    {
        // Drop the whole measurement packet, never a prefix of retained stamps.
        // The existing full Web lifecycle packets are untouched if they fit.
        value["native_measurement"] = json!({"status":"UNKNOWN","export_fault":"MeasurementEnvelopeOverflow",
            "required_json_bytes":required_json_bytes,"retained_stamps_exported":false});
        bytes = serde_json::to_vec(&value)?;
    }
    if bytes.len() > limit && measurement {
        // Full Web lifecycle data cannot fit the combined envelope either.
        // Emit only explicit loss, not truncated packets or a lifecycle summary.
        bytes = serde_json::to_vec(
            &json!({"schema":1,"event":"native-measurement-export-loss","status":"UNKNOWN",
            "export_fault":"CombinedEnvelopeOverflow","required_json_bytes":required_json_bytes,
            "measurement_evidence":"NOT_EXPORTED","web_lifecycle_evidence":"NOT_EXPORTED"}),
        )?;
    }
    ensure!(
        bytes.len() <= limit,
        "completion JSON exceeds bounded envelope"
    );
    bytes.push(b'\n');
    Ok(bytes)
}

fn completion_bytes(value: Value) -> Result<Vec<u8>> {
    let limit = if includes_measurement(&value) {
        MEASUREMENT_EXPORT_LIMIT
    } else {
        LEGACY_WEB_EXPORT_LIMIT
    };
    completion_bytes_at_limit(value, limit)
}

pub(crate) fn emit(value: Value) -> Result<()> {
    let bytes = completion_bytes(value)?;
    std::io::stdout().lock().write_all(&bytes)?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/measurement/clock.rs"]
mod tests;
