//! Android JNI bindings delegating directly to [`crate::dispatch_command_json`] (`WO-131`).

use std::panic::{AssertUnwindSafe, catch_unwind};

use jni::JNIEnv;
use jni::objects::{JObject, JString};
use jni::sys::jstring;

use crate::client::BridgeResponse;

/// JNI entry point for `com.schrodingerbox.mobile.bridge.NativePeerBridge.nativeInvoke(String)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_schrodingerbox_mobile_bridge_NativePeerBridge_nativeInvoke<
    'local,
>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    command_json: JString<'local>,
) -> jstring {
    let response_json = match catch_unwind(AssertUnwindSafe(|| {
        if command_json.is_null() {
            return BridgeResponse::err("null_command", "commandJson is null").to_json_string();
        }
        match env.get_string(&command_json) {
            Ok(java_str) => {
                let input: String = java_str.into();
                crate::dispatch_command_json(&input)
            }
            Err(err) => BridgeResponse::err(
                "jni_string_error",
                format!("failed to read commandJson string: {err}"),
            )
            .to_json_string(),
        }
    })) {
        Ok(json) => json,
        Err(_) => BridgeResponse::err("panic", "unhandled panic inside nativeInvoke")
            .to_json_string(),
    };

    match env.new_string(&response_json) {
        Ok(jstr) => jstr.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}
