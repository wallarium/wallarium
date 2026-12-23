#include <stddef.h>
#include <stdio.h>
#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_browser_capi.h"
#include "include/capi/cef_client_capi.h"
#include "include/capi/cef_render_handler_capi.h"
#include "include/capi/cef_request_handler_capi.h"
_Static_assert(sizeof(cef_request_handler_t) == 128, "request handler generated size matches C");
_Static_assert(offsetof(cef_request_handler_t, on_before_browse) == 40, "navigation callback generated offset matches C");
_Static_assert(sizeof(cef_dev_tools_message_observer_t) == 80, "DevTools observer generated size matches C");
_Static_assert(offsetof(cef_dev_tools_message_observer_t, on_dev_tools_method_result) == 48, "DevTools result callback offset matches C");
_Static_assert(sizeof(cef_registration_t) == 40, "DevTools registration generated size matches C");
_Static_assert(sizeof(cef_load_handler_t) == 72, "load handler generated size matches native C");
_Static_assert(offsetof(cef_load_handler_t, on_loading_state_change) == 40, "loading callback generated offset matches native C");
_Static_assert(sizeof(cef_frame_t) == 248, "frame generated size matches native C");
_Static_assert(offsetof(cef_frame_t, is_main) == 160, "main frame generated offset matches native C");
_Static_assert(offsetof(cef_frame_t, get_url) == 200, "frame URL generated offset matches native C");
_Static_assert(sizeof(cef_audio_parameters_t) == 24, "audio parameters generated size matches C");
_Static_assert(sizeof(cef_audio_handler_t) == 80, "audio handler generated size matches C");
_Static_assert(offsetof(cef_audio_handler_t, on_audio_stream_packet) == 56, "PCM callback offset matches C");
_Static_assert(sizeof(cef_display_handler_t) == 128, "display handler generated size matches C");
_Static_assert(offsetof(cef_display_handler_t, on_console_message) == 88, "console callback offset matches C");
_Static_assert(sizeof(cef_render_process_handler_t) == 112, "render process handler size matches C");
_Static_assert(offsetof(cef_render_process_handler_t, on_context_created) == 72, "context callback offset matches C");
_Static_assert(sizeof(cef_v8_context_t) == 112, "V8 context size matches C");
_Static_assert(sizeof(cef_v8_value_t) == 456, "V8 value size matches C");
_Static_assert(sizeof(cef_v8_handler_t) == 48, "V8 handler size matches C");
_Static_assert(sizeof(cef_v8_exception_t) == 104, "V8 exception size matches C");
_Static_assert(sizeof(cef_list_value_t) == 264, "list value size matches C");
_Static_assert(sizeof(cef_value_t) == 216, "value size matches C");
_Static_assert(sizeof(cef_process_message_t) == 88, "process message size matches C");
// Factory signatures are checked without invoking V8 or initializing CEF.
_Static_assert(_Generic(&cef_v8_value_create_null, cef_v8_value_t *(*)(void): 1, default: 0), "V8 null factory exact C signature");
_Static_assert(_Generic(&cef_v8_value_create_bool, cef_v8_value_t *(*)(int): 1, default: 0), "V8 bool factory exact C signature");
_Static_assert(_Generic(&cef_v8_value_create_string, cef_v8_value_t *(*)(const cef_string_t *): 1, default: 0), "V8 string factory exact C signature");
_Static_assert(_Generic(&cef_v8_value_create_object, cef_v8_value_t *(*)(cef_v8_accessor_t *, cef_v8_interceptor_t *): 1, default: 0), "V8 object factory exact C signature");
int main(void) {
  printf("{\"api_version\":%d,\"platform_hash\":\"%s\",\"cef_settings_t\":%zu,\"cef_window_info_t\":%zu,\"cef_app_t\":%zu,\"cef_client_t\":%zu,\"cef_render_handler_t\":%zu,\"paint_offset\":%zu}\n",
    CEF_API_VERSION, CEF_API_HASH_PLATFORM, sizeof(cef_settings_t),
    sizeof(cef_window_info_t),sizeof(cef_app_t),sizeof(cef_client_t),
    sizeof(cef_render_handler_t),offsetof(cef_render_handler_t,on_paint));
}
