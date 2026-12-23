//! Shared Rust mobile peer client with C-ABI & Android JNI bindings (`WO-131`).
//!
//! Reuses `workbench-core`'s real Ed25519 identity, `sbpair2:` codec, `sb-pair/1` first-time
//! remote enrollment handshake, and `workbench-peer/1` mTLS + TCP/WSS Relay RPC client.

pub mod client;
pub mod events;
pub mod ffi;

#[cfg(target_os = "android")]
pub mod jni_bridge;

use std::sync::OnceLock;

pub use client::{
    BridgeCommand, BridgeError, BridgeResponse, HostConnectionStatus, InvitePreview,
    MobileIdentityInfo, MobilePeerBridge, PairedHostRecord, ResolutionPayloadInput,
};
pub use events::{
    DEFAULT_EVENT_QUEUE_CAPACITY, EventQueue, MobileBridgeEvent, MobileNotificationEvent,
    MobileNotificationKind, NotificationTracker, current_unix_ms,
};

static GLOBAL_BRIDGE: OnceLock<Result<MobilePeerBridge, String>> = OnceLock::new();

fn global_bridge() -> Result<&'static MobilePeerBridge, String> {
    match GLOBAL_BRIDGE.get_or_init(|| MobilePeerBridge::new().map_err(|err| err.message)) {
        Ok(bridge) => Ok(bridge),
        Err(msg) => Err(msg.clone()),
    }
}

/// Global JSON command dispatcher shared identically by Android JNI (`nativeInvoke`),
/// C-ABI (`sb_mobile_invoke`), and integration tests.
pub fn dispatch_command_json(command_json: &str) -> String {
    match global_bridge() {
        Ok(bridge) => bridge.dispatch_command_json(command_json),
        Err(msg) => BridgeResponse::err("bridge_init_failed", msg).to_json_string(),
    }
}
