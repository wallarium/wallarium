//! Bounded first errors by DevTools category for helper startup diagnostics.

/// Input cap also bounds serde_json's parsing allocations; its recursion limit remains enabled.
pub(super) const MAX_EVENT_BYTES: usize = 16 * 1024;
// Six records of at most 256 escaped bytes plus one short summary stay below
// 2 KiB total, including when reports are drained in separate helper turns.
const CATEGORY_NAMES: [&str; 6] = [
    "network",
    "security",
    "log-other",
    "exception",
    "console-error",
    "unknown",
];
const MAX_SLOT_REPORT_BYTES: usize = 256;
const MAX_TOTAL_REPORT_BYTES: usize = 2048;

// Bound after escaping; never cut a UTF-8 character or an escape sequence.
fn escaped(text: &str, budget: usize) -> (String, bool) {
    let mut result = String::new();
    for character in text.chars() {
        let escaped = character.escape_debug();
        let bytes: usize = escaped.clone().map(char::len_utf8).sum();
        if result.len() + bytes > budget {
            return (result, true);
        }
        result.extend(escaped);
    }
    (result, false)
}

#[derive(Debug)]
struct Text<const N: usize> {
    bytes: [u8; N],
    length: usize,
    truncated: bool,
}
impl<const N: usize> Text<N> {
    fn new(text: &str) -> Self {
        let mut length = text.len().min(N);
        while !text.is_char_boundary(length) {
            length -= 1;
        }
        let mut bytes = [0; N];
        bytes[..length].copy_from_slice(&text.as_bytes()[..length]);
        Self {
            bytes,
            length,
            truncated: length < text.len(),
        }
    }
    fn as_str(&self) -> &str {
        // Constructed only from a UTF-8 string at a character boundary.
        std::str::from_utf8(&self.bytes[..self.length]).unwrap_or("")
    }
}

#[derive(Debug)]
struct Entry {
    text: Text<160>,
    source: Text<24>,
    url: Text<72>,
    unknown: bool,
    truncated: bool,
    reported: bool,
}
impl Entry {
    fn new(text: &str, source: &str, url: &str, unknown: bool, truncated: bool) -> Self {
        let text = Text::new(text);
        let source = Text::new(source);
        let url = Text::new(url);
        let truncated = truncated || text.truncated || source.truncated || url.truncated;
        Self {
            text,
            source,
            url,
            unknown,
            truncated,
            reported: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Event {
    Log,
    Exception,
    Console,
}
impl Event {
    pub(super) fn from_method(method: &[u16]) -> Option<Self> {
        [
            ("Log.entryAdded", Self::Log),
            ("Runtime.exceptionThrown", Self::Exception),
            ("Runtime.consoleAPICalled", Self::Console),
        ]
        .into_iter()
        .find_map(|(name, event)| {
            method
                .iter()
                .copied()
                .eq(name.encode_utf16())
                .then_some(event)
        })
    }
}

#[derive(Debug)]
pub(super) struct FirstError {
    slots: [Option<Entry>; 6],
    enable_ids: [Option<i32>; 2],
    enable_acks: [Option<bool>; 2],
}
impl FirstError {
    pub(super) fn new() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            enable_ids: [None; 2],
            enable_acks: [None; 2],
        }
    }

    pub(super) fn enabling(&mut self, domain: usize, id: i32) {
        self.enable_ids[domain] = Some(id);
    }

    pub(super) fn acknowledge(&mut self, id: i32, success: bool) -> bool {
        if let Some(domain) = self
            .enable_ids
            .iter()
            .position(|expected| *expected == Some(id))
        {
            self.enable_acks[domain] = Some(success);
            true
        } else {
            false
        }
    }

    pub(super) fn summary(&self) -> String {
        let mut present = 0u8;
        let mut truncated = 0u8;
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(entry) = slot {
                present |= 1 << index;
                if entry.truncated {
                    truncated |= 1 << index;
                }
            }
        }
        format!(
            "CEF startup summary log={:?}/{:?} runtime={:?}/{:?} present=0x{present:02x} truncated=0x{truncated:02x} absence_is_success=false",
            self.enable_ids[0], self.enable_acks[0], self.enable_ids[1], self.enable_acks[1],
        )
    }

    pub(super) fn finished(&self) -> bool {
        self.slots.iter().all(Option::is_some)
    }

    pub(super) fn observe(&mut self, event: Event, bounded: &[u8], oversize: bool) {
        if self.finished() || bounded.len() > MAX_EVENT_BYTES {
            return;
        }
        // Never parse an arbitrary prefix; oversized/malformed recognized events
        // occupy only unknown, leaving the actual error categories available.
        let value = if oversize {
            None
        } else {
            serde_json::from_slice::<serde_json::Value>(bounded).ok()
        };
        let (category, entry) = if let Some(value) = value.as_ref() {
            match event {
                Event::Log => {
                    let entry = &value["entry"];
                    if entry["level"] != "error" {
                        return;
                    }
                    let source = entry["source"].as_str().unwrap_or("");
                    let category = match source {
                        "network" => 0,
                        "security" => 1,
                        _ => 2,
                    };
                    (
                        category,
                        Entry::new(
                            entry["text"].as_str().unwrap_or(""),
                            source,
                            entry["url"].as_str().unwrap_or(""),
                            false,
                            false,
                        ),
                    )
                }
                Event::Exception => {
                    let detail = &value["exceptionDetails"];
                    let text = detail["exception"]["description"]
                        .as_str()
                        .or_else(|| detail["text"].as_str())
                        .unwrap_or("exception details unavailable");
                    (
                        3,
                        Entry::new(
                            text,
                            "runtime",
                            detail["url"].as_str().unwrap_or(""),
                            false,
                            false,
                        ),
                    )
                }
                Event::Console => {
                    if value["type"] != "error" {
                        return;
                    }
                    let args = value["args"].as_array();
                    let text = args
                        .and_then(|args| args.first())
                        .and_then(|arg| {
                            arg["value"]
                                .as_str()
                                .or_else(|| arg["description"].as_str())
                        })
                        .unwrap_or("console.error argument unavailable");
                    let url = value["stackTrace"]["callFrames"][0]["url"]
                        .as_str()
                        .unwrap_or("");
                    (
                        4,
                        Entry::new(
                            text,
                            "console",
                            url,
                            false,
                            args.is_some_and(|args| args.len() > 1),
                        ),
                    )
                }
            }
        } else {
            (
                5,
                Entry::new(
                    if oversize {
                        "event exceeds input cap"
                    } else {
                        "event JSON invalid"
                    },
                    "unknown",
                    "",
                    true,
                    oversize,
                ),
            )
        };
        if self.slots[category].is_none() {
            self.slots[category] = Some(entry);
        }
    }

    pub(super) fn report(&mut self) -> Option<String> {
        let mut report = String::new();
        for (category, slot) in self.slots.iter_mut().enumerate() {
            let Some(entry) = slot else {
                continue;
            };
            if entry.reported {
                continue;
            }
            entry.reported = true;
            let (text, text_cut) = escaped(entry.text.as_str(), 80);
            let (source, source_cut) = escaped(entry.source.as_str(), 16);
            let (url, url_cut) = escaped(entry.url.as_str(), 32);
            entry.truncated |= text_cut || source_cut || url_cut;
            use std::fmt::Write as _;
            let start = report.len();
            let _ = write!(
                report,
                "CEF startup category={} text=\"{}\" src=\"{}\" url=\"{}\" truncated={} unknown={}; ",
                CATEGORY_NAMES[category], text, source, url, entry.truncated, entry.unknown
            );
            debug_assert!(report.len() - start <= MAX_SLOT_REPORT_BYTES);
        }
        debug_assert!(report.len() < MAX_TOTAL_REPORT_BYTES);
        (!report.is_empty()).then_some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_diagnostic_favicon_cannot_mask_security_runtime_or_console() {
        let mut first = FirstError::new();
        for _ in 0..100 {
            first.observe(
                Event::Log,
                br#"{"entry":{"level":"info","source":"security"}}"#,
                false,
            );
        }
        assert!(first.summary().contains("present=0x00"));
        for (event, json) in [
            (
                Event::Log,
                r#"{"entry":{"level":"error","source":"network","text":"HTTP404 favicon.ico","url":"http://localhost/favicon.ico"}}"#,
            ),
            (
                Event::Log,
                r#"{"entry":{"level":"error","source":"security","text":"CSP blocked blob","url":"http://localhost/index.html"}}"#,
            ),
            (
                Event::Exception,
                r#"{"exceptionDetails":{"text":"Uncaught","exception":{"description":"Unity startup exception"}}}"#,
            ),
            (
                Event::Console,
                r#"{"type":"error","args":[{"value":"Unity console error"}]}"#,
            ),
            (
                Event::Log,
                r#"{"entry":{"level":"error","source":"javascript","text":"other script error"}}"#,
            ),
        ] {
            first.observe(event, json.as_bytes(), false);
        }
        assert!(!first.finished(), "unknown slot remains available");
        let report = first.report().unwrap();
        for expected in [
            "HTTP404 favicon.ico",
            "CSP blocked blob",
            "Unity startup exception",
            "Unity console error",
            "other script error",
            "http://localhost/favicon.ico",
        ] {
            assert!(report.contains(expected), "missing {expected}");
        }
        assert!(first.report().is_none());
        first.observe(
            Event::Log,
            br#"{"entry":{"level":"error","source":"security","text":"later CSP"}}"#,
            false,
        );
        assert!(
            first.report().is_none(),
            "category is first-only after draining"
        );
        first.observe(Event::Exception, b"invalid", false);
        assert!(first.finished());
        assert!(first.report().unwrap().contains("category=unknown"));
        assert!(first.report().is_none());
    }

    #[test]
    fn startup_diagnostic_accepts_exact_method_names() {
        for (name, event) in [
            ("Runtime.exceptionThrown", Event::Exception),
            ("Runtime.consoleAPICalled", Event::Console),
            ("Log.entryAdded", Event::Log),
        ] {
            assert_eq!(
                Event::from_method(&name.encode_utf16().collect::<Vec<_>>()),
                Some(event)
            );
        }
        assert_eq!(
            Event::from_method(&"Log.entryAddedExtra".encode_utf16().collect::<Vec<_>>()),
            None
        );
    }

    #[test]
    fn startup_diagnostic_enable_results_do_not_consume_error_slot() {
        let mut first = FirstError::new();
        first.enabling(0, 1);
        first.enabling(1, 2);
        assert!(first.acknowledge(1, true));
        assert!(first.acknowledge(2, false));
        assert!(!first.acknowledge(3, true));
        let summary = first.summary();
        assert!(
            summary.contains("log=Some(1)/Some(true) runtime=Some(2)/Some(false) present=0x00")
        );
        assert!(summary.contains("absence_is_success=false"));
    }

    #[test]
    fn startup_diagnostic_all_slots_and_escaped_output_stay_bounded() {
        let mut first = FirstError::new();
        let text = "\0\n\r\u{1b}é".repeat(100);
        for source in ["network", "security", "javascript"] {
            let json = serde_json::json!({"entry":{"level":"error","source":source,"text":text,"url":text}}).to_string();
            first.observe(Event::Log, json.as_bytes(), false);
        }
        let json = serde_json::json!({"exceptionDetails":{"text":text,"url":text}}).to_string();
        first.observe(Event::Exception, json.as_bytes(), false);
        let json = serde_json::json!({"type":"error","args":[{"value":text}],"stackTrace":{"callFrames":[{"url":text}]}}).to_string();
        first.observe(Event::Console, json.as_bytes(), false);
        first.observe(Event::Log, &vec![b'x'; MAX_EVENT_BYTES], true);
        assert!(first.finished());
        let report = first.report().unwrap();
        assert!(!report.chars().any(char::is_control));
        assert!(report.contains("truncated=true unknown=true"));
        assert!(report.len() + first.summary().len() < MAX_TOTAL_REPORT_BYTES);
        assert!(first.report().is_none());
        let mut oversized = FirstError::new();
        oversized.observe(Event::Exception, &vec![b'x'; MAX_EVENT_BYTES + 1], false);
        assert!(oversized.summary().contains("present=0x00"));
    }
}
