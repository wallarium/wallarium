//! CPU public-loader proof; the appointed native Tint assets remain external.
#![cfg(target_os = "linux")]
#[path = "support/ordered_effects.rs"]
mod controls;

#[test]
fn mixed_order_literal_tables_distinguish_reordering_reset_padding_and_wrong_current_extent() {
    controls::validate_literal_controls().unwrap();
    assert_eq!(
        &controls::expected(controls::Order::NativeFirst)[..4],
        &[223, 141, 57, 255]
    );
    assert_eq!(
        &controls::expected(controls::Order::AuthoredFirst)[..4],
        &[54, 122, 188, 255]
    );
}

#[test]
#[ignore = "CPU-only exact public JSON loader/worker proof; appointed native shared-assets and fresh source/test/worker bindings required"]
fn mixed_json_order_preflight_cpu_only() -> Result<(), String> {
    let suite = controls::prepare()?;
    controls::check(suite.deadline)?;
    if suite.cases.len() != 5 {
        return Err("expected five public loader cases".into());
    }
    for case in &suite.cases {
        if [case.scene.width, case.scene.height] != controls::EXTENT
            || case.expected.len() != 140
            || case.label.is_empty()
        {
            return Err("prepared case extent/evidence mismatch".into());
        }
    }
    suite.verify()?;
    controls::write(&suite.root.join("cpu-success.txt"),b"PASS publicJSONorders=2 preparedScenes=5 Current0uninitialized7,5,7,5 legacyDefault999preserved disabledTintpositionsRetained; GPU_NOT_CREATED\n")
}
