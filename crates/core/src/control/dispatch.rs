//! Non-blocking Harness dispatch guards and Codex tool-call binding primitives.
//!
//! Enforces two M4-01 invariants:
//! 1. At most 1 pending turn launch per local thread at any time (prevents cross-turn
//!    interleaving when a previous turn launch is cancelled or slow).
//! 2. Every Codex dynamic tool callback binds `(connection_generation, native_thread_id,
//!    turn_id, call_id)` so stale replies from a prior process generation or cancelled
//!    turn can never collide with a new connection or turn.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Canonical identity tuple reserved for Codex `item/tool/call` bidirectional callbacks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodexToolCallBinding {
    pub connection_generation: u64,
    pub native_thread_id: String,
    pub turn_id: String,
    pub call_id: String,
}

impl CodexToolCallBinding {
    pub fn new(
        connection_generation: u64,
        native_thread_id: impl Into<String>,
        turn_id: impl Into<String>,
        call_id: impl Into<String>,
    ) -> Self {
        Self {
            connection_generation,
            native_thread_id: native_thread_id.into(),
            turn_id: turn_id.into(),
            call_id: call_id.into(),
        }
    }

    /// Returns `true` only when `self` matches the live process generation and expected thread/turn.
    pub fn matches_live_turn(
        &self,
        live_generation: u64,
        expected_native_thread_id: &str,
        expected_turn_id: Option<&str>,
    ) -> bool {
        if self.connection_generation != live_generation
            || self.native_thread_id != expected_native_thread_id
        {
            return false;
        }
        match expected_turn_id {
            Some(turn_id) if !turn_id.is_empty() => self.turn_id == turn_id,
            _ => true,
        }
    }
}

/// Monotonic token uniquely identifying one pending turn launch attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PendingTurnLaunch {
    pub launch_id: u64,
    pub connection_generation: u64,
}

/// Error returned when attempting to start a second concurrent turn launch on the same thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingTurnLaunchConflict {
    pub thread_id: String,
    pub existing: PendingTurnLaunch,
}

/// Per-thread guard ensuring at most 1 in-flight (`thread/start` / `thread/resume` / `turn/start`)
/// launch exists for any local thread, scoped to the live Harness `connection_generation`.
#[derive(Debug, Default)]
pub struct PendingTurnLaunchGuard {
    next_launch_id: AtomicU64,
    pending: HashMap<String, PendingTurnLaunch>,
}

impl PendingTurnLaunchGuard {
    pub fn new() -> Self {
        Self {
            next_launch_id: AtomicU64::new(1),
            pending: HashMap::new(),
        }
    }

    /// Reserves the single pending-launch slot for `thread_id` bound to `connection_generation`.
    pub fn begin_launch(
        &mut self,
        thread_id: &str,
        connection_generation: u64,
    ) -> Result<PendingTurnLaunch, PendingTurnLaunchConflict> {
        if let Some(&existing) = self.pending.get(thread_id) {
            return Err(PendingTurnLaunchConflict {
                thread_id: thread_id.to_string(),
                existing,
            });
        }
        let token = PendingTurnLaunch {
            launch_id: self.next_launch_id.fetch_add(1, Ordering::Relaxed),
            connection_generation,
        };
        self.pending.insert(thread_id.to_string(), token);
        Ok(token)
    }

    /// Returns `true` if `thread_id` currently has an in-flight turn launch.
    pub fn has_pending(&self, thread_id: &str) -> bool {
        self.pending.contains_key(thread_id)
    }

    /// Returns `true` if `token` is still the active pending launch for `thread_id`
    /// under `live_generation`.
    pub fn is_current(
        &self,
        thread_id: &str,
        token: PendingTurnLaunch,
        live_generation: u64,
    ) -> bool {
        self.pending
            .get(thread_id)
            .is_some_and(|&active| active == token && active.connection_generation == live_generation)
    }

    /// Completes and releases the pending slot only if `token` still matches `live_generation`.
    pub fn complete(
        &mut self,
        thread_id: &str,
        token: PendingTurnLaunch,
        live_generation: u64,
    ) -> bool {
        if self.is_current(thread_id, token, live_generation) {
            self.pending.remove(thread_id);
            true
        } else {
            false
        }
    }

    /// Cancels any pending launch for `thread_id` (e.g. on `StopTurn`), invalidating late callbacks.
    pub fn cancel(&mut self, thread_id: &str) -> Option<PendingTurnLaunch> {
        self.pending.remove(thread_id)
    }

    /// Invalidates all pending launches tied to a closed/reclaimed `connection_generation`.
    pub fn cancel_generation(&mut self, generation: u64) -> Vec<String> {
        let stale: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, token)| token.connection_generation == generation)
            .map(|(tid, _)| tid.clone())
            .collect();
        for tid in &stale {
            self.pending.remove(tid);
        }
        stale
    }

    /// Clears all pending launches (e.g. during full Codex shutdown).
    pub fn clear(&mut self) -> Vec<String> {
        self.pending.drain().map(|(tid, _)| tid).collect()
    }

    /// Lists all local thread IDs currently holding a pending launch slot.
    pub fn pending_thread_ids(&self) -> Vec<String> {
        self.pending.keys().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}
