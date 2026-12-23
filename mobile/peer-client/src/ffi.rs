//! C-ABI bindings for iOS SwiftUI (Bridging Header) and native C callers (`WO-131`).
//!
//! Exports two minimal functions:
//! - [`sb_mobile_invoke`]: dispatches a UTF-8 JSON command and returns a newly allocated UTF-8 JSON
//!   C string that the caller MUST free via [`sb_mobile_free_string`].
//! - [`sb_mobile_free_string`]: frees a string previously returned by [`sb_mobile_invoke`].

use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::client::BridgeResponse;

fn into_c_string_ptr(raw: String) -> *mut c_char {
    let sanitized = if raw.as_bytes().contains(&0) {
        raw.replace('\0', "")
    } else {
        raw
    };
    match CString::new(sanitized) {
        Ok(cstr) => cstr.into_raw(),
        Err(_) => CString::new(
            r#"{"ok":false,"error_code":"ffi_encoding_error","error_message":"response contained interior NUL"}"#,
        )
        .expect("static JSON has no NUL")
        .into_raw(),
    }
}

/// Invokes the shared mobile peer bridge with a UTF-8 JSON command string.
///
/// # Safety
/// - `command_json` must be either null or a valid NUL-terminated UTF-8 C string.
/// - The returned pointer must be released exactly once by calling [`sb_mobile_free_string`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sb_mobile_invoke(command_json: *const c_char) -> *mut c_char {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if command_json.is_null() {
            return BridgeResponse::err("null_command", "command_json pointer is null")
                .to_json_string();
        }
        // SAFETY: Caller guarantees `command_json` is a valid NUL-terminated C string.
        let cstr = unsafe { CStr::from_ptr(command_json) };
        match cstr.to_str() {
            Ok(text) => crate::dispatch_command_json(text),
            Err(err) => BridgeResponse::err(
                "invalid_utf8",
                format!("command_json is not valid UTF-8: {err}"),
            )
            .to_json_string(),
        }
    }));

    match outcome {
        Ok(json) => into_c_string_ptr(json),
        Err(_) => into_c_string_ptr(
            BridgeResponse::err("panic", "unhandled panic inside sb_mobile_invoke")
                .to_json_string(),
        ),
    }
}

/// Frees a C string previously returned by [`sb_mobile_invoke`].
///
/// # Safety
/// - `ptr` must be either null or a pointer previously returned by [`sb_mobile_invoke`] that has
///   not yet been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sb_mobile_free_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` was created by `CString::into_raw` inside `sb_mobile_invoke`.
    let _ = unsafe { CString::from_raw(ptr) };
}
