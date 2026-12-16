//! The exact host desired-token/config/transfer implementation, no native process.
use super::*;
use serde_json::json;
use std::collections::BTreeMap;
use wlr_content::PropertySnapshot;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-property-host-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        Self(root)
    }
    fn snapshot(&self, properties: serde_json::Value) -> PropertySnapshot {
        std::fs::write(
            self.0.join("project.json"),
            serde_json::to_vec(
                &json!({"type":"web","file":"index.html","general":{"properties":properties}}),
            )
            .unwrap(),
        )
        .unwrap();
        wlr_content::load_project(&self.0)
            .unwrap()
            .property_snapshot()
            .unwrap()
    }
    fn preset(&self, values: serde_json::Value) -> PropertySnapshot {
        let preset = self.0.join("preset");
        std::fs::create_dir_all(&preset).unwrap();
        std::fs::write(
            preset.join("project.json"),
            serde_json::to_vec(&json!({"dependency":"base","preset":values})).unwrap(),
        )
        .unwrap();
        wlr_content::resolve_project(&preset, &BTreeMap::from([("base".into(), self.0.clone())]))
            .unwrap()
            .properties()
            .clone()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn config() -> CefConfig {
    CefConfig {
        helper: PathBuf::from("never-executed"),
        runtime: PathBuf::from("never-loaded"),
        lifetime: CefLifetime::Continuous,
        timezone: "UTC".into(),
        local_audio: false,
        frame_rate: 30,
        properties: None,
        hardware: None,
        gpu_frames: GpuFrameConfig::default(),
        tools: crate::cef_tools::CefTools::unexecuted(),
        injected_fault: None,
        contained_service: false,
        contained_parent: None,
    }
}
#[test]
fn accepted_desired_tokens_schema_failure_overflow_and_recovery_share_exact_data() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot(json!({"x":{"value":1},"absent":{"type":"textinput"}}));
    let configured = config().with_user_properties(&snapshot).unwrap();
    assert_eq!(
        configured.property_argument().as_deref(),
        Some("--wlr-properties=1")
    );
    assert!(config().property_argument().is_none());
    let retained = configured.properties.as_ref().unwrap();
    assert!(retained.updated(&snapshot).unwrap().is_none());
    let changed = fixture.preset(json!({"x":2,"absent":null}));
    let desired = retained.updated(&changed).unwrap().unwrap();
    assert_eq!(desired.revision, 2);
    let before = retained.snapshot.bytes().to_vec();
    let different = fixture.snapshot(json!({"x":{"value":1}}));
    assert!(matches!(
        retained.updated(&different),
        Err(WebError::Unsupported(_))
    ));
    assert_eq!(retained.revision, 1);
    assert_eq!(retained.snapshot.bytes(), before);
    let exhausted = RetainedProperties {
        revision: u64::MAX,
        snapshot: std::sync::Arc::clone(&retained.snapshot),
    };
    assert!(
        exhausted.updated(&snapshot).unwrap().is_none(),
        "no-op at max is still no-op"
    );
    assert!(exhausted.updated(&changed).is_err());
    assert_eq!(exhausted.revision, u64::MAX);
    let mut launch = configured.clone();
    launch.properties = Some(desired.clone());
    let recipe = LaunchRecipe {
        instance: crate::CefInstanceId::fresh().unwrap(),
        config: launch,
        root: std::sync::Arc::new(File::open("/dev/null").unwrap()),
        entry: "not-opened".into(),
        pointer_ordinal: 0,
    };
    let recovered = recipe.clone();
    assert_eq!(
        recovered.config.property_argument().as_deref(),
        Some("--wlr-properties=2")
    );
    assert!(std::sync::Arc::ptr_eq(
        &desired.snapshot,
        &recovered.config.properties.as_ref().unwrap().snapshot
    ));
}
#[test]
fn real_host_packets_are_atomic_and_reconstruct_large_immutable_snapshot() {
    let f = Fixture::new();
    let snapshot = f.snapshot(json!({"x":{"value":"z".repeat(70000)}}));
    let model = std::sync::Arc::new(
        crate::cef_properties::UserProperties::from_snapshot(&snapshot).unwrap(),
    );
    let mut transfer = crate::cef_property_wire::Transfer::new(7, std::sync::Arc::clone(&model));
    let mut assembly = crate::cef_property_wire::Assembly::default();
    let mut packet = [0; crate::cef_property_wire::PACKET];
    let mut count = 0;
    loop {
        let size = transfer.packet(crate::CefViewId::FIRST, &mut packet);
        assert!(size <= 4096);
        let original = packet;
        // WouldBlock/Interrupted caller leaves transfer unchanged; retry is exact.
        assert_eq!(transfer.packet(crate::CefViewId::FIRST, &mut packet), size);
        assert_eq!(packet, original);
        let chunk = assembly
            .push(&packet[..size], Duration::ZERO)
            .unwrap()
            .unwrap();
        assert_eq!(chunk.consumed, size);
        count += 1;
        let done = transfer.sent(size);
        if let Some((revision, bytes)) = chunk.complete {
            assert!(done);
            assert_eq!(revision, 7);
            assert_eq!(bytes, model.bytes());
            break;
        }
        assert!(!done);
    }
    assert!(count > 16);
    assert_eq!(transfer.revision(), 7);
}
