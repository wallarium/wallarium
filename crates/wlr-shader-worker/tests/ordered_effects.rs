//! CPU public-loader checks for native Tint and authored effects in JSON order.
#![cfg(target_os = "linux")]
#[path = "support/ordered_effects.rs"]
pub mod controls;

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
#[ignore = "needs private originals: Wallpaper Engine shared assets with the native Tint shaders (WLR_ORDER_SHARED_ASSETS), plus WLR_SHADER_WORKER"]
fn mixed_json_order_preflight_cpu_only() -> Result<(), String> {
    let suite = controls::prepare()?;
    if suite.cases.len() != 5 {
        return Err("expected five public loader cases".into());
    }
    for case in &suite.cases {
        if [case.scene.width, case.scene.height] != controls::EXTENT
            || case.expected.len() != 140
            || case.label.is_empty()
        {
            return Err(format!(
                "{}: prepared scene {}x{}, expected buffer {} bytes",
                case.label,
                case.scene.width,
                case.scene.height,
                case.expected.len()
            ));
        }
    }
    Ok(())
}
