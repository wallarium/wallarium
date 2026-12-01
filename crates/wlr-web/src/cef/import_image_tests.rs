//! Fake C tables exercise actual eval ownership/error path; no CEF/V8 execution.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
#[repr(C)]
struct Native<T> {
    table: T,
    references: AtomicUsize,
}
unsafe extern "C" fn retain<T>(base: *mut cef_base_ref_counted_t) {
    // SAFETY: installed only in this exact repr(C) Native<T>, base/table at0.
    unsafe { &*base.cast::<Native<T>>() }
        .references
        .fetch_add(1, Ordering::Relaxed);
}
unsafe extern "C" fn release<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: same exact registered Native<T>; Box root owns storage until test end.
    i32::from(
        unsafe { &*base.cast::<Native<T>>() }
            .references
            .fetch_sub(1, Ordering::Relaxed)
            == 1,
    )
}
#[repr(C)]
struct Context {
    table: cef_v8_context_t,
    references: AtomicUsize,
    returned: *mut cef_v8_value_t,
    exception: *mut cef_v8_exception_t,
    status: i32,
    calls: AtomicUsize,
}
unsafe extern "C" fn context_retain(base: *mut cef_base_ref_counted_t) {
    // SAFETY: only registered Context allocation with base/table at0.
    unsafe { &*base.cast::<Context>() }
        .references
        .fetch_add(1, Ordering::Relaxed);
}
unsafe extern "C" fn context_release(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: same Context registration and caller-owned Box storage.
    i32::from(
        unsafe { &*base.cast::<Context>() }
            .references
            .fetch_sub(1, Ordering::Relaxed)
            == 1,
    )
}
unsafe extern "C" fn function(_: *mut cef_v8_value_t) -> i32 {
    1
}
unsafe extern "C" fn eval(
    context: *mut cef_v8_context_t,
    code: *const cef_string_t,
    _: *const cef_string_t,
    line: i32,
    returned: *mut *mut cef_v8_value_t,
    exception: *mut *mut cef_v8_exception_t,
) -> i32 {
    // SAFETY: evaluate supplies live text/out pointers and the exact registered
    // whole Context allocation. Test roots keep both output interfaces alive.
    unsafe {
        let context = &*context.cast::<Context>();
        let code = &*code;
        let units = std::slice::from_raw_parts(code.str_, code.length);
        assert_eq!(String::from_utf16(units).unwrap(), FACTORY);
        assert_eq!(line, 1);
        context.calls.fetch_add(1, Ordering::Relaxed);
        *returned = Ref::borrowed(context.returned).map_or(std::ptr::null_mut(), Ref::transfer);
        *exception = Ref::borrowed(context.exception).map_or(std::ptr::null_mut(), Ref::transfer);
        context.status
    }
}
#[test]
fn actual_evaluate_rejects_native_exception_null_and_failure_releasing_both_outputs() {
    // SAFETY: generated tables are C POD with nullable function pointers; only
    // the exact reference/explicit is_function callbacks below are used.
    let (mut value_table, mut exception_table, mut context_table): (
        cef_v8_value_t,
        cef_v8_exception_t,
        cef_v8_context_t,
    ) = unsafe { std::mem::zeroed() };
    value_table.base.size = std::mem::size_of::<cef_v8_value_t>();
    value_table.base.add_ref = Some(retain::<cef_v8_value_t>);
    value_table.base.release = Some(release::<cef_v8_value_t>);
    value_table.is_function = Some(function);
    exception_table.base.size = std::mem::size_of::<cef_v8_exception_t>();
    exception_table.base.add_ref = Some(retain::<cef_v8_exception_t>);
    exception_table.base.release = Some(release::<cef_v8_exception_t>);
    context_table.base.size = std::mem::size_of::<cef_v8_context_t>();
    context_table.base.add_ref = Some(context_retain);
    context_table.base.release = Some(context_release);
    context_table.eval = Some(eval);
    let mut value = Box::new(Native {
        table: value_table,
        references: AtomicUsize::new(1),
    });
    let mut exception = Box::new(Native {
        table: exception_table,
        references: AtomicUsize::new(1),
    });
    for (status, with_value, with_exception, success) in [
        (0, true, true, false),
        (1, true, true, false),
        (1, false, false, false),
        (0, false, false, false),
        (1, true, false, true),
    ] {
        let mut context = Box::new(Context {
            table: context_table,
            references: AtomicUsize::new(1),
            returned: if with_value {
                std::ptr::from_mut(&mut *value).cast()
            } else {
                std::ptr::null_mut()
            },
            exception: if with_exception {
                std::ptr::from_mut(&mut *exception).cast()
            } else {
                std::ptr::null_mut()
            },
            status,
            calls: AtomicUsize::new(0),
        });
        // SAFETY: whole stable Context allocation, registered native base functions,
        // same thread; evaluate invokes only our fake eval, no real V8/native library.
        let retained =
            unsafe { Ref::borrowed(std::ptr::from_mut(&mut *context).cast::<cef_v8_context_t>()) }
                .unwrap();
        // SAFETY: retained fake context remains live; fake eval transfers exact +1
        // references and reads only the fixed trusted string/out parameters.
        let result = unsafe { evaluate(&retained) };
        assert_eq!(result.is_ok(), success);
        drop(result);
        drop(retained);
        assert_eq!(context.calls.load(Ordering::Relaxed), 1);
        assert_eq!(context.references.load(Ordering::Relaxed), 1);
        assert_eq!(value.references.load(Ordering::Relaxed), 1);
        assert_eq!(exception.references.load(Ordering::Relaxed), 1);
    }
}
#[test]
fn shared_real_catalogue_parser_accepts_only_bounded_canonical_selected_slots() {
    for count in [1, 32] {
        let catalogue = Catalogue::parse(&format!("{}:{count}", "a".repeat(32))).unwrap();
        assert_eq!(catalogue.namespace(), "a".repeat(32));
        assert_eq!(catalogue.count(), count);
    }
    for bad in [
        "".into(),
        format!("{}:0", "a".repeat(32)),
        format!("{}:33", "a".repeat(32)),
        format!("{}:01", "a".repeat(32)),
        format!("{}:+1", "a".repeat(32)),
        format!("{}:1", "A".repeat(32)),
        format!("{}:1:2", "a".repeat(32)),
        format!("{}:1", "a".repeat(33)),
        format!("{}:1\n", "a".repeat(32)),
    ] {
        assert!(Catalogue::parse(&bad).is_err());
    }
}
