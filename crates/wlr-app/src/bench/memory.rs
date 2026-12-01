//! Process memory and DRM client accounting from `/proc/self` (no root).
//!
//! PSS comes from `smaps_rollup`; GPU engine time and GPU memory from the
//! DRM fdinfo of this process (`drm-engine-*`, `drm-resident-*`,
//! `drm-total-*`, keys of the kernel DRM client usage stats). One client may
//! be reachable through several descriptors (dup), so clients are keyed by
//! `drm-pdev` and `drm-client-id` and counted once.
use std::collections::BTreeMap;

/// Engine busy nanoseconds and memory KiB summed over this process's DRM clients.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Drm {
    /// `drm-engine-<name>` in ns, cumulative.
    pub engine_ns: BTreeMap<String, u64>,
    /// `drm-resident-<region>` in KiB, current.
    pub resident_kib: BTreeMap<String, u64>,
    /// `drm-total-<region>` in KiB, current.
    pub total_kib: BTreeMap<String, u64>,
    pub clients: usize,
}

/// A value of `NUMBER [UNIT]` in base units (ns or KiB).
fn amount(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: u64 = parts.next()?.parse().ok()?;
    Some(match parts.next() {
        None | Some("ns" | "KiB" | "kB") => number,
        Some("MiB") => number * 1024,
        Some("GiB") => number * 1024 * 1024,
        Some(_) => return None,
    })
}

/// Parses one fdinfo record; `None` if it is not a DRM client.
fn client(record: &str) -> Option<(String, BTreeMap<String, u64>)> {
    let fields: BTreeMap<&str, &str> = record
        .lines()
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect();
    let id = fields.get("drm-client-id")?;
    let key = format!("{}:{id}", fields.get("drm-pdev").unwrap_or(&""));
    let values = fields
        .iter()
        .filter(|(name, _)| name.starts_with("drm-") && !name.starts_with("drm-engine-capacity"))
        .filter_map(|(name, value)| Some(((*name).to_owned(), amount(value)?)))
        .collect();
    Some((key, values))
}

pub(crate) fn drm() -> Drm {
    let mut clients = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc/self/fdinfo") {
        for entry in entries.flatten() {
            if let Ok(record) = std::fs::read_to_string(entry.path())
                && let Some((key, values)) = client(&record)
            {
                clients.insert(key, values);
            }
        }
    }
    let mut drm = Drm {
        clients: clients.len(),
        ..Drm::default()
    };
    for values in clients.values() {
        for (name, value) in values {
            let (map, rest) = if let Some(rest) = name.strip_prefix("drm-engine-") {
                (&mut drm.engine_ns, rest)
            } else if let Some(rest) = name.strip_prefix("drm-resident-") {
                (&mut drm.resident_kib, rest)
            } else if let Some(rest) = name.strip_prefix("drm-total-") {
                (&mut drm.total_kib, rest)
            } else {
                continue;
            };
            *map.entry(rest.to_owned()).or_insert(0) += value;
        }
    }
    drm
}

/// `(Pss, Rss)` of this process in KiB from `smaps_rollup`.
pub(crate) fn pss_rss_kib() -> Option<(u64, u64)> {
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    let field = |key: &str| {
        rollup
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(amount)
    };
    Some((field("Pss:")?, field("Rss:")?))
}

#[cfg(test)]
mod tests {
    #[test]
    fn i915_record_parses_engines_and_regions() {
        let record = "pos:\t0\nflags:\t02104002\ndrm-driver:\ti915\ndrm-client-id:\t16\n\
            drm-pdev:\t0000:00:02.0\ndrm-total-system0:\t1286268 KiB\n\
            drm-resident-system0:\t310536 KiB\ndrm-engine-render:\t5150 ns\n\
            drm-engine-capacity-video:\t2\ndrm-engine-video:\t0 ns\n";
        let (key, values) = super::client(record).unwrap();
        assert_eq!(key, "0000:00:02.0:16");
        assert_eq!(values["drm-engine-render"], 5150);
        assert_eq!(values["drm-resident-system0"], 310_536);
        assert!(!values.contains_key("drm-engine-capacity-video"));
        assert!(super::client("pos:\t0\nflags:\t0\n").is_none());
    }

    #[test]
    fn own_pss_is_readable() {
        let (pss, rss) = super::pss_rss_kib().unwrap();
        assert!(pss > 0 && rss >= pss / 2, "{pss} {rss}");
    }
}
