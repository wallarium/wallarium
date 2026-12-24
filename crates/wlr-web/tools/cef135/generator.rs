use std::{env, error::Error, fs, path::Path};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let root = args.next().ok_or("expected CEF source root")?;
    let output = args.next().ok_or("expected output Rust path")?;
    let kept_classes = [
        "cef_app_t",
        "cef_client_t",
        "cef_render_handler_t",
        "cef_life_span_handler_t",
        "cef_browser_process_handler_t",
        "cef_browser_t",
        "cef_browser_host_t",
        "cef_command_line_t",
        "cef_base_ref_counted_t",
        "cef_scheme_handler_factory_t",
        "cef_scheme_registrar_t",
        "cef_resource_handler_t",
        "cef_request_handler_t",
        "cef_resource_request_handler_t",
        "cef_request_t",
        "cef_response_t",
        "cef_callback_t",
        "cef_resource_read_callback_t",
        "cef_resource_skip_callback_t",
        "cef_request_context_t",
        "cef_load_handler_t",
        "cef_frame_t",
        "cef_render_process_handler_t",
        "cef_v8_context_t",
        "cef_v8_value_t",
        "cef_v8_handler_t",
        "cef_v8_exception_t",
        "cef_list_value_t",
        "cef_value_t",
        "cef_process_message_t",
        "cef_audio_handler_t",
        "cef_display_handler_t",
        "cef_dev_tools_message_observer_t",
        "cef_registration_t",
    ];
    let mut builder = bindgen::Builder::default()
        .raw_line(fs::read_to_string(Path::new(&root).join("LICENSE.txt"))?)
        .raw_line("// CEF cbc1c5b766aec457ec3a565ea4c738bfc6066564; API13500; x86_64 Linux")
        .header_contents("cef_osr.h", "#include \"include/capi/cef_app_capi.h\"\n#include \"include/capi/cef_browser_capi.h\"\n#include \"include/capi/cef_client_capi.h\"\n#include \"include/capi/cef_render_handler_capi.h\"\n#include \"include/capi/cef_scheme_capi.h\"\n#include \"include/cef_version_info.h\"\n")
        .clang_arg(format!("-I{root}"))
        .clang_arg("-DCEF_API_VERSION=13500")
        .clang_arg("--target=x86_64-unknown-linux-gnu")
        .clang_arg("-xc")
        .allowlist_type("cef_(app|client|render_handler|life_span_handler|browser_process_handler|browser|browser_host|command_line|base_ref_counted|settings|window_info|main_args|browser_settings|rect|screen_info|string_utf16|paint_element_type|scheme_handler_factory|scheme_registrar|resource_handler|request_handler|resource_request_handler|request|response|callback|resource_read_callback|resource_skip_callback|request_context|load_handler|frame|render_process_handler|v8_context|v8_value|v8_handler|v8_exception|list_value|value|process_message|audio_handler|display_handler|audio_parameters|channel_layout|dev_tools_message_observer|registration)_t")
        .allowlist_function("cef_(api_hash|api_version|version_info|execute_process|initialize|shutdown|run_message_loop|do_message_loop_work|quit_message_loop|browser_host_create_browser|register_scheme_handler_factory|clear_scheme_handler_factories|string_utf8_to_utf16|string_utf16_clear|string_userfree_utf16_free|process_message_create|list_value_create|v8_context_get_current_context|v8_value_create_function|v8_value_create_array|v8_value_create_double|v8_value_create_undefined|v8_value_create_null|v8_value_create_bool|v8_value_create_string|v8_value_create_object)")
        .allowlist_var("CEF_(API_VERSION.*|API_HASH.*|COMMIT_HASH|VERSION.*|CHROME.*)")
        .dynamic_library_name("CefApi")
        .dynamic_link_require_all(true)
        .wrap_unsafe_ops(true)
        .rust_target("1.85.0".parse()?)
        .rust_edition(bindgen::RustEdition::Edition2024)
        .raw_line("pub const CEF_API_VERSION: i32 = 13500;")
        .layout_tests(true)
        .derive_default(false)
        .generate_comments(false);
    // Other CEF object classes are only referenced by pointer in this narrow
    // helper. Preserve generated opaque representations instead of hand layouts.
    for entry in fs::read_dir(Path::new(&root).join("include/capi"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "h") {
            for line in fs::read_to_string(path)?.lines() {
                if let Some(name) = line
                    .strip_prefix("typedef struct _")
                    .and_then(|line| line.strip_suffix(" {"))
                    && !kept_classes.contains(&name)
                {
                    builder = builder.opaque_type(format!("_?{name}"));
                }
            }
        }
    }
    builder.generate()?.write_to_file(output)?;
    Ok(())
}
