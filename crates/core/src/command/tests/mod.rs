use super::*;

mod agy;
mod bili;
mod codex;
mod delegation;
mod peer;
mod pi;
mod runtime;
mod stall_check;
mod v3_19_fork;

fn wait_event(handle: &CoreHandle, guard: &mut EventSeqGuard) -> SequencedEvent {
    let ev = handle
        .recv_event_timeout(Duration::from_secs(3))
        .expect("expected sequenced event before timeout");
    guard
        .accept(ev)
        .expect("core runtime must emit strictly monotonic seq numbers")
}
