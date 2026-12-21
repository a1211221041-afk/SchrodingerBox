//! Curated Endfield-inspired finite precision motion primitives (`V4-10`..`V4-13`).
//!
//! All animations obey four hard invariants:
//! 1. Finite bounded duration (<= 360ms / 140ms / 180-220ms critically-damped / 180ms / 200ms).
//! 2. Immediately interruptible and released upon completion (zero idle repaint loops).
//! 3. `cx.reduce_motion() == true` settles every channel in 0ms without requesting frames.
//! 4. Strictly built atop `gpui-base 0.13.0` `motion` (`Spring`, `Easing::cubic_bezier`, `animate_keyframes`).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gpui::{App, SharedString, Window};
use gpui_base::animation::ease_out_cubic;
use gpui_base::motion::{
    Easing, Keyframe, Keyframes, Spring, Timing, TransitionId, animate_keyframes,
};

/// `V4-10`: Cold-start empty-state precision ignition total duration (320-360ms, <= 360ms).
pub const COLD_START_IGNITION_DURATION: Duration = Duration::from_millis(350);
/// `V4-11`: Send & Approve primary button bottom-edge sweep duration (exact 140ms).
pub const CORE_BUTTON_SWEEP_DURATION: Duration = Duration::from_millis(140);
/// `V4-12`: Critically-damped spring response for 3-tab inspector & 6-page settings nav (180-220ms).
pub const CRITICALLY_DAMPED_SPRING_RESPONSE: Duration = Duration::from_millis(200);
/// `V4-12`: Dropdowns & popovers pulse ease-out duration (90-120ms).
pub const POPOVER_PULSE_DURATION: Duration = Duration::from_millis(105);
/// `V4-13`: Composer top-edge 1px electric-cyan turn-start sweep duration (exact 180ms).
pub const TURN_START_SWEEP_DURATION: Duration = Duration::from_millis(180);
/// `V4-13`: Settings Peers host/relay lock confirmation feedback duration (exact 200ms).
pub const PEER_LOCK_FEEDBACK_DURATION: Duration = Duration::from_millis(200);

/// Fixed width (DIP) shared by inline Approval primary confirm buttons (`V4-11`).
pub const APPROVAL_PRIMARY_BTN_WIDTH: f32 = 82.0;

/// Process-lifetime guard ensuring cold-start precision ignition (`V4-10`) runs at most once per
/// `App` launch and never replays when reopening the main window from the Windows system tray.
#[derive(Debug, Clone, Copy, Default)]
pub struct ColdStartIgnitionClaimed;

impl gpui::Global for ColdStartIgnitionClaimed {}

/// Returns the `gpui-base 0.13.0` critically-damped `Spring` (`response = 200ms`, `damping = 1.0`)
/// guaranteeing zero overshoot and velocity-preserving mid-flight retargeting (`V4-12`).
pub const fn critically_damped_spring(epsilon: f32) -> Spring {
    Spring::new(CRITICALLY_DAMPED_SPRING_RESPONSE)
        .with_damping(1.0)
        .with_epsilon(epsilon)
}

/// Returns `cubic_bezier(0.05, 0.95, 0.15, 1.00)` for 90-120ms popover pulse ease-out (`V4-12`).
pub fn popover_pulse_easing() -> Easing {
    Easing::cubic_bezier(0.05, 0.95, 0.15, 1.00).expect("valid popover pulse cubic bezier")
}

/// Samples a one-shot 105ms pulse ease-out (`0.0 -> 1.0`) via `gpui_base::motion::animate_keyframes`.
///
/// Immediately returns `1.0` without scheduling animation frames when `cx.reduce_motion()` is `true`,
/// and stops requesting frames as soon as 105ms elapses.
pub fn sample_popover_pulse(
    channel: &'static str,
    generation: u64,
    window: &mut Window,
    cx: &mut App,
) -> f32 {
    let id = TransitionId::from((
        SharedString::from(channel),
        SharedString::from(generation.to_string()),
    ));
    let keyframes = Keyframes::try_new([Keyframe::new(0.0, 0.0_f32), Keyframe::new(1.0, 1.0_f32)])
        .expect("valid popover pulse keyframes");
    let timing = Timing::new(POPOVER_PULSE_DURATION).ease(popover_pulse_easing());
    animate_keyframes(id, &keyframes, timing, window, cx)
        .value
        .clamp(0.0, 1.0)
}

fn sub_progress(elapsed: Duration, start_ms: u64, end_ms: u64) -> f32 {
    let e_ms = elapsed.as_secs_f32() * 1000.0;
    let s = start_ms as f32;
    let e = end_ms as f32;
    if e <= s {
        return if e_ms >= s { 1.0 } else { 0.0 };
    }
    let raw = ((e_ms - s) / (e - s)).clamp(0.0, 1.0);
    ease_out_cubic(raw)
}

/// Sampled 3-beat channels for the cold-start empty-state precision ignition (`V4-10`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IgnitionSample {
    pub active: bool,
    /// `0..=1`: `✧` brand emblem hairline bracket expansion (0..130ms).
    pub emblem_expand: f32,
    /// `0..=1`: 「薛定谔的魔盒」 title horizontal Block Wipe reveal (80..230ms).
    pub title_wipe: f32,
    /// `0..=1`: empty-state composer top-edge 1px Trim Path sweep (170..350ms).
    pub dock_trim: f32,
}

impl IgnitionSample {
    pub const SETTLED: Self = Self {
        active: false,
        emblem_expand: 1.0,
        title_wipe: 1.0,
        dock_trim: 1.0,
    };
}

/// One-shot finite state machine for cold-start empty-state precision ignition (`V4-10`, <= 360ms).
///
/// Consumed permanently once completed, interrupted (typing, clicking, switching thread, opening
/// overlays), or skipped (`reduce_motion == true`, tray reopen, or non-empty initial thread).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColdStartIgnitionState {
    Active { started_at: Instant },
    Consumed,
}

impl ColdStartIgnitionState {
    pub fn new(should_ignite: bool, reduce_motion: bool, now: Instant) -> Self {
        if should_ignite && !reduce_motion {
            Self::Active { started_at: now }
        } else {
            Self::Consumed
        }
    }

    #[cfg(test)]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active { .. })
    }

    /// Immediately settles and consumes ignition (called on typing, clicks, thread switch, etc.).
    /// Returns `true` if ignition was actively playing and just got interrupted.
    pub fn interrupt(&mut self) -> bool {
        if matches!(self, Self::Active { .. }) {
            *self = Self::Consumed;
            true
        } else {
            false
        }
    }

    pub fn sample(&mut self, now: Instant, reduce_motion: bool) -> IgnitionSample {
        let Self::Active { started_at } = *self else {
            return IgnitionSample::SETTLED;
        };
        if reduce_motion {
            *self = Self::Consumed;
            return IgnitionSample::SETTLED;
        }
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= COLD_START_IGNITION_DURATION {
            *self = Self::Consumed;
            return IgnitionSample::SETTLED;
        }
        IgnitionSample {
            active: true,
            emblem_expand: sub_progress(elapsed, 0, 130),
            title_wipe: sub_progress(elapsed, 80, 230),
            dock_trim: sub_progress(elapsed, 170, 350),
        }
    }
}

/// Finite 140ms one-shot bottom-edge sweep state for Send & Approve buttons (`V4-11`).
///
/// Releases its active slot immediately after 140ms so idle frames stay at 0.
#[derive(Debug, Clone, Default)]
pub struct BottomEdgeSweepState {
    active: Option<(String, Instant)>,
}

impl BottomEdgeSweepState {
    pub const COMPOSER_SEND_KEY: &'static str = "composer-send";

    pub fn approve_key(card_id: &str) -> String {
        format!("approve::{card_id}")
    }

    pub fn trigger(&mut self, key: impl Into<String>, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        self.active = Some((key.into(), now));
        true
    }

    pub fn sample(&mut self, key: &str, now: Instant, reduce_motion: bool) -> Option<f32> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_key, started_at) = self.active.as_ref()?;
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= CORE_BUTTON_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        if active_key != key {
            return None;
        }
        let t = (elapsed.as_secs_f32() / CORE_BUTTON_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    /// Returns the active `(card_id, eased_progress)` if an approval sweep is currently running.
    pub fn sample_active_approval(
        &mut self,
        now: Instant,
        reduce_motion: bool,
    ) -> Option<(String, f32)> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_key, started_at) = self.active.as_ref()?;
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= CORE_BUTTON_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        let card_id = active_key.strip_prefix("approve::")?;
        let t = (elapsed.as_secs_f32() / CORE_BUTTON_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some((card_id.to_string(), ease_out_cubic(t)))
    }

    pub fn is_active_at(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        if let Some((_, started_at)) = self.active
            && now.saturating_duration_since(started_at) >= CORE_BUTTON_SWEEP_DURATION
        {
            self.active = None;
        }
        self.active.is_some()
    }
}

/// Truthful foreground execution signal priority for the composer status strip (`V4-13`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForegroundSignalState {
    #[default]
    Idle,
    Running,
    PendingAttention,
    Error,
}

/// One-shot 180ms electric-cyan top-edge sweep when a foreground turn genuinely starts (`V4-13`).
///
/// Immediately cancels if `reduce_motion` is enabled or the thread leaves `ForegroundSignalState::Running`
/// (e.g., entering `PendingAttention` turns amber right away with zero residual cyan sweep).
#[derive(Debug, Clone, Default)]
pub struct TurnStartSweepState {
    active: Option<(String, Instant)>,
}

impl TurnStartSweepState {
    pub fn trigger(
        &mut self,
        thread_id: impl Into<String>,
        now: Instant,
        reduce_motion: bool,
    ) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        self.active = Some((thread_id.into(), now));
        true
    }

    /// Transfers an active sweep from an optimistic placeholder thread ID to its committed ID.
    pub fn rekey(&mut self, old_thread_id: &str, new_thread_id: impl Into<String>) {
        if let Some((ref mut tid, _)) = self.active
            && tid == old_thread_id
        {
            *tid = new_thread_id.into();
        }
    }

    pub fn sample(
        &mut self,
        thread_id: &str,
        signal: ForegroundSignalState,
        now: Instant,
        reduce_motion: bool,
    ) -> Option<f32> {
        if reduce_motion {
            self.active = None;
            return None;
        }
        let (active_tid, started_at) = self.active.as_ref()?;
        if active_tid != thread_id {
            return None;
        }
        if signal != ForegroundSignalState::Running {
            self.active = None;
            return None;
        }
        let elapsed = now.saturating_duration_since(*started_at);
        if elapsed >= TURN_START_SWEEP_DURATION {
            self.active = None;
            return None;
        }
        let t = (elapsed.as_secs_f32() / TURN_START_SWEEP_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    pub fn is_active_at(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active = None;
            return false;
        }
        if let Some((_, started_at)) = self.active
            && now.saturating_duration_since(started_at) >= TURN_START_SWEEP_DURATION
        {
            self.active = None;
        }
        self.active.is_some()
    }
}

/// One-shot 200ms lock confirmation state for Settings `Peers` host & relay badges (`V4-13`).
#[derive(Debug, Clone, Default)]
pub struct PeerLockFeedbackState {
    active: BTreeMap<String, Instant>,
}

impl PeerLockFeedbackState {
    pub const RELAY_KEY: &'static str = "__relay__";

    pub fn trigger(&mut self, key: impl Into<String>, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active.clear();
            return false;
        }
        self.active.insert(key.into(), now);
        true
    }

    pub fn sample(&mut self, key: &str, now: Instant, reduce_motion: bool) -> Option<f32> {
        if reduce_motion {
            self.active.clear();
            return None;
        }
        let started_at = self.active.get(key).copied()?;
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= PEER_LOCK_FEEDBACK_DURATION {
            self.active.remove(key);
            return None;
        }
        let t =
            (elapsed.as_secs_f32() / PEER_LOCK_FEEDBACK_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        Some(ease_out_cubic(t))
    }

    pub fn prune_and_is_active(&mut self, now: Instant, reduce_motion: bool) -> bool {
        if reduce_motion {
            self.active.clear();
            return false;
        }
        self.active
            .retain(|_, started_at| now.saturating_duration_since(*started_at) < PEER_LOCK_FEEDBACK_DURATION);
        !self.active.is_empty()
    }
}

/// Per-render snapshot synced by `WorkbenchShell::render` for `composer/`, `cards/`, and `thread/`
/// so child renderers stay stateless and zero-allocation (`V4-10`, `V4-11`, `V4-12`, `V4-13`).
#[derive(Debug, Clone, Default)]
pub struct ShellMotionSnapshot {
    pub ignition_active: bool,
    pub ignition_emblem_expand: f32,
    pub ignition_title_wipe: f32,
    pub ignition_dock_trim: f32,
    pub send_button_sweep: Option<f32>,
    pub approve_card_sweep: Option<(String, f32)>,
    pub turn_start_sweep: Option<f32>,
    pub foreground_signal: ForegroundSignalState,
    pub composer_menu_gen: u64,
    pub slash_menu_gen: u64,
    pub mention_menu_gen: u64,
    pub workspace_quick_menu_gen: u64,
    pub header_more_menu_gen: u64,
    pub palette_open_gen: u64,
}

impl gpui::Global for ShellMotionSnapshot {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_10_cold_start_ignition_plays_once_and_skips_on_interrupt_or_reduce_motion() {
        let t0 = Instant::now();
        let mut ig = ColdStartIgnitionState::new(true, false, t0);
        assert!(ig.is_active());

        let s0 = ig.sample(t0, false);
        assert!(s0.active);
        assert_eq!(s0.emblem_expand, 0.0);
        assert_eq!(s0.title_wipe, 0.0);
        assert_eq!(s0.dock_trim, 0.0);

        let s_mid = ig.sample(t0 + Duration::from_millis(180), false);
        assert!(s_mid.active);
        assert_eq!(s_mid.emblem_expand, 1.0);
        assert!(s_mid.title_wipe > 0.0 && s_mid.title_wipe < 1.0);
        assert!(s_mid.dock_trim > 0.0 && s_mid.dock_trim < 1.0);

        // Once 350ms finishes, state transitions to Consumed and stops requesting frames.
        let s_end = ig.sample(t0 + COLD_START_IGNITION_DURATION, false);
        assert_eq!(s_end, IgnitionSample::SETTLED);
        assert!(!ig.is_active());

        // Interrupting mid-flight immediately settles & consumes.
        let mut ig_int = ColdStartIgnitionState::new(true, false, t0);
        assert!(ig_int.interrupt());
        assert!(!ig_int.interrupt());
        assert_eq!(
            ig_int.sample(t0 + Duration::from_millis(50), false),
            IgnitionSample::SETTLED
        );

        // reduce_motion == true skips in 0ms.
        let mut ig_red = ColdStartIgnitionState::new(true, true, t0);
        assert!(!ig_red.is_active());
        assert_eq!(ig_red.sample(t0, true), IgnitionSample::SETTLED);

        // Cold-start disabled (e.g., tray reopen or restored thread) never activates.
        let mut ig_skip = ColdStartIgnitionState::new(false, false, t0);
        assert!(!ig_skip.is_active());
        assert_eq!(ig_skip.sample(t0, false), IgnitionSample::SETTLED);
    }

    #[test]
    fn v4_11_button_140ms_sweep_settles_once_and_respects_reduce_motion() {
        let t0 = Instant::now();
        let mut sweep = BottomEdgeSweepState::default();

        // reduce_motion skips triggering completely.
        assert!(!sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, true));
        assert!(!sweep.is_active_at(t0, true));
        assert_eq!(
            sweep.sample(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, true),
            None
        );

        // Normal trigger runs across 0..140ms then releases state.
        assert!(sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, false));
        let mid = sweep
            .sample(
                BottomEdgeSweepState::COMPOSER_SEND_KEY,
                t0 + Duration::from_millis(70),
                false,
            )
            .expect("mid-sweep active");
        assert!(mid > 0.0 && mid < 1.0);
        assert!(sweep.is_active_at(t0 + Duration::from_millis(70), false));

        assert_eq!(
            sweep.sample(
                BottomEdgeSweepState::COMPOSER_SEND_KEY,
                t0 + CORE_BUTTON_SWEEP_DURATION,
                false
            ),
            None
        );
        assert!(!sweep.is_active_at(t0 + CORE_BUTTON_SWEEP_DURATION, false));

        // Approval card sweep keys independently.
        let approve_key = BottomEdgeSweepState::approve_key("appr-1");
        assert!(sweep.trigger(approve_key, t0, false));
        let (cid, prog) = sweep
            .sample_active_approval(t0 + Duration::from_millis(50), false)
            .expect("approval sweep active");
        assert_eq!(cid, "appr-1");
        assert!(prog > 0.0 && prog < 1.0);
        assert_eq!(
            sweep.sample_active_approval(t0 + CORE_BUTTON_SWEEP_DURATION, false),
            None
        );
    }

    #[test]
    fn v4_12_critically_damped_spring_zero_overshoot_and_seamless_retarget() {
        use gpui::{SpringConfig, SpringState};

        let policy = critically_damped_spring(0.001);
        assert_eq!(policy.epsilon(), 0.001);
        // Construct matching SpringConfig from gpui-base's Spring::config formula:
        // omega = TAU / response_secs, stiffness = omega^2, damping = 2 * 1.0 * omega.
        let omega = std::f32::consts::TAU / CRITICALLY_DAMPED_SPRING_RESPONSE.as_secs_f32();
        let config = SpringConfig::new(omega * omega, 2.0 * 1.0 * omega, 1.0);
        let (_, zeta) = config.canonical();
        assert!((zeta - 1.0).abs() < 1e-4, "expected damping ratio 1.0, got {zeta}");

        // 1. Travel 0.0 -> 2.0 with zero overshoot.
        let mut state = SpringState {
            position: 0.0,
            velocity: 0.0,
        };
        let dt = 1.0 / 60.0;
        let mut max_pos = 0.0_f32;
        for _ in 0..60 {
            state = config.step(state, 2.0, dt);
            max_pos = max_pos.max(state.position);
            assert!(
                state.position <= 2.0 + 1e-4,
                "critical damping must not overshoot 2.0, got {}",
                state.position
            );
        }
        assert!(config.is_settled(state, 2.0, 0.001));

        // 2. Mid-flight reversal (0.0 -> 2.0, then retargeted to 1.0 at 50ms) carries velocity
        // continuously and converges cleanly without oscillation.
        let mut rev = SpringState {
            position: 0.0,
            velocity: 0.0,
        };
        for _ in 0..3 {
            rev = config.step(rev, 2.0, dt);
        }
        let pos_at_switch = rev.position;
        let vel_at_switch = rev.velocity;
        assert!(pos_at_switch > 0.0 && pos_at_switch < 1.0);
        assert!(vel_at_switch > 0.0);

        let after_one_frame = config.step(rev, 1.0, dt);
        assert!(
            after_one_frame.position > pos_at_switch,
            "spring should preserve momentum before reversing"
        );
        for _ in 0..60 {
            rev = config.step(rev, 1.0, dt);
        }
        assert!(config.is_settled(rev, 1.0, 0.001));

        // 3. Popover pulse curve is strictly valid and monotonic in [0, 1].
        let pulse = popover_pulse_easing();
        assert_eq!(pulse.sample(0.0), 0.0);
        assert!(pulse.sample(0.25) > 0.5, "fast pulse ease-out starts briskly");
        assert_eq!(pulse.sample(1.0), 1.0);
    }

    #[test]
    fn v4_13_turn_start_180ms_and_peer_lock_200ms_settle_once_and_cancel_on_pending_or_reduce_motion() {
        let t0 = Instant::now();
        let mut turn = TurnStartSweepState::default();

        // Optimistic temp ID rekeys cleanly to real ID without restarting.
        assert!(turn.trigger("tmp-1", t0, false));
        turn.rekey("tmp-1", "thr-real");
        let p = turn
            .sample(
                "thr-real",
                ForegroundSignalState::Running,
                t0 + Duration::from_millis(90),
                false,
            )
            .expect("180ms sweep active on real thread");
        assert!(p > 0.0 && p < 1.0);

        // Entering PendingAttention cancels cyan sweep immediately (amber indicator takes over).
        assert_eq!(
            turn.sample(
                "thr-real",
                ForegroundSignalState::PendingAttention,
                t0 + Duration::from_millis(100),
                false
            ),
            None
        );
        assert!(!turn.is_active_at(t0 + Duration::from_millis(100), false));

        // Re-trigger and finish at 180ms.
        assert!(turn.trigger("thr-2", t0, false));
        assert_eq!(
            turn.sample(
                "thr-2",
                ForegroundSignalState::Running,
                t0 + TURN_START_SWEEP_DURATION,
                false
            ),
            None
        );
        assert!(!turn.is_active_at(t0 + TURN_START_SWEEP_DURATION, false));

        // reduce_motion skips turn sweep.
        assert!(!turn.trigger("thr-3", t0, true));

        // Peer 200ms lock feedback.
        let mut peer_lock = PeerLockFeedbackState::default();
        assert!(!peer_lock.trigger("host-a", t0, true));
        assert!(peer_lock.trigger("host-a", t0, false));
        assert!(peer_lock.trigger(PeerLockFeedbackState::RELAY_KEY, t0, false));
        assert!(
            peer_lock
                .sample("host-a", t0 + Duration::from_millis(100), false)
                .is_some()
        );
        assert_eq!(
            peer_lock.sample("host-a", t0 + PEER_LOCK_FEEDBACK_DURATION, false),
            None
        );
        assert!(!peer_lock.prune_and_is_active(t0 + PEER_LOCK_FEEDBACK_DURATION, false));
    }

    #[test]
    fn v4_reduce_motion_0ms_settle_and_zero_idle_repaint_contract() {
        // Finite duration bounds per V4-10..V4-13.
        assert!(
            COLD_START_IGNITION_DURATION >= Duration::from_millis(320)
                && COLD_START_IGNITION_DURATION <= Duration::from_millis(360)
        );
        assert_eq!(CORE_BUTTON_SWEEP_DURATION, Duration::from_millis(140));
        assert!(
            CRITICALLY_DAMPED_SPRING_RESPONSE >= Duration::from_millis(180)
                && CRITICALLY_DAMPED_SPRING_RESPONSE <= Duration::from_millis(220)
        );
        assert!(
            POPOVER_PULSE_DURATION >= Duration::from_millis(90)
                && POPOVER_PULSE_DURATION <= Duration::from_millis(120)
        );
        assert_eq!(TURN_START_SWEEP_DURATION, Duration::from_millis(180));
        assert_eq!(PEER_LOCK_FEEDBACK_DURATION, Duration::from_millis(200));

        // Popover pulse ease-out is monotonic without overshoot.
        let pulse = popover_pulse_easing();
        let mut prev = 0.0_f32;
        for step in 0..=20 {
            let t = step as f32 / 20.0;
            let v = pulse.sample(t);
            assert!(v >= prev - 1e-5 && v <= 1.0 + 1e-5, "step {t}: {v}");
            prev = v;
        }
        assert!(pulse.sample(0.25) > 0.7);
        assert_eq!(pulse.sample(1.0), 1.0);

        // Switching reduce_motion to true settles every active channel in 0ms and stops repaints.
        let t0 = Instant::now();
        let mut ig = ColdStartIgnitionState::new(true, false, t0);
        let mut btn_sweep = BottomEdgeSweepState::default();
        let mut turn_sweep = TurnStartSweepState::default();
        let mut peer_lock = PeerLockFeedbackState::default();

        assert!(btn_sweep.trigger(BottomEdgeSweepState::COMPOSER_SEND_KEY, t0, false));
        assert!(turn_sweep.trigger("thr-1", t0, false));
        assert!(peer_lock.trigger("host-1", t0, false));

        // Mid-flight at +40ms: normal mode reports active; reduce_motion=true settles all in 0ms.
        let mid = t0 + Duration::from_millis(40);
        assert!(btn_sweep.is_active_at(mid, false));
        assert!(turn_sweep.is_active_at(mid, false));
        assert!(peer_lock.prune_and_is_active(mid, false));

        assert_eq!(ig.sample(mid, true), IgnitionSample::SETTLED);
        assert_eq!(
            btn_sweep.sample(BottomEdgeSweepState::COMPOSER_SEND_KEY, mid, true),
            None
        );
        assert!(!btn_sweep.is_active_at(mid, true));
        assert_eq!(
            turn_sweep.sample("thr-1", ForegroundSignalState::Running, mid, true),
            None
        );
        assert!(!turn_sweep.is_active_at(mid, true));
        assert_eq!(peer_lock.sample("host-1", mid, true), None);
        assert!(!peer_lock.prune_and_is_active(mid, true));
    }
}
