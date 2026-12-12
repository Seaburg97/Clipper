//! Gesture decisions shared by the native floating ball and regression tests.
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BallAction {
    Main,
    Station,
    Favorites,
}

#[derive(Clone, Copy)]
enum PressState {
    Idle,
    Pressed {
        origin: (i32, i32),
        started: Instant,
    },
    Dragging,
    Consumed,
}

pub struct BallGesture {
    press: PressState,
    last_click: Option<(Instant, (i32, i32))>,
}
impl BallGesture {
    pub const HOLD: Duration = Duration::from_millis(250);
    pub const fn new() -> Self {
        Self {
            press: PressState::Idle,
            last_click: None,
        }
    }

    pub fn down(
        &mut self,
        point: (i32, i32),
        now: Instant,
        double_interval: Duration,
    ) -> Option<BallAction> {
        if self.last_click.take().is_some_and(|(released, previous)| {
            now.saturating_duration_since(released) <= double_interval
                && Self::near(point, previous)
        }) {
            self.press = PressState::Consumed;
            return Some(BallAction::Favorites);
        }
        self.press = PressState::Pressed {
            origin: point,
            started: now,
        };
        None
    }

    pub fn moved(&mut self, point: (i32, i32)) -> bool {
        if let PressState::Pressed { origin, .. } = self.press {
            if !Self::near(point, origin) {
                self.press = PressState::Dragging;
                self.last_click = None;
                return true;
            }
        }
        false
    }

    /// One-shot timers may arrive slightly early; retain the exact deadline.
    pub fn hold_remaining(&self, now: Instant) -> Option<Duration> {
        match self.press {
            PressState::Pressed { started, .. } =>
                Some(Self::HOLD.saturating_sub(now.saturating_duration_since(started))),
            _ => None,
        }
    }

    pub fn held(&mut self, now: Instant) -> Option<BallAction> {
        if let PressState::Pressed { started, .. } = self.press {
            if now.saturating_duration_since(started) >= Self::HOLD {
                self.press = PressState::Consumed;
                self.last_click = None;
                return Some(BallAction::Station);
            }
        }
        None
    }

    pub fn up(&mut self, point: (i32, i32), now: Instant) -> Option<BallAction> {
        let state = std::mem::replace(&mut self.press, PressState::Idle);
        if let PressState::Pressed { origin, started } = state {
            if Self::near(point, origin) {
                if now.saturating_duration_since(started) >= Self::HOLD {
                    self.last_click = None;
                    return Some(BallAction::Station);
                }
                self.last_click = Some((now, point));
                return Some(BallAction::Main);
            }
        }
        None
    }

    pub fn capture_lost(&mut self) {
        if !matches!(self.press, PressState::Idle) {
            self.cancel();
        }
    }

    pub fn cancel(&mut self) {
        self.press = PressState::Idle;
        self.last_click = None;
    }

    fn near(a: (i32, i32), b: (i32, i32)) -> bool {
        a.0.abs_diff(b.0) <= 8 && a.1.abs_diff(b.1) <= 8
    }
}

/// One popup request may be queued or open across a nested Windows menu loop.
pub struct PopupMenuGate(std::sync::atomic::AtomicBool);
impl PopupMenuGate {
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }
    pub fn try_queue(&self) -> bool {
        self.0
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }
    pub fn finish(&self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub fn covers_monitor(window: (i32, i32, i32, i32), monitor: (i32, i32, i32, i32)) -> bool {
    window.0 <= monitor.0 + 1
        && window.1 <= monitor.1 + 1
        && window.2 >= monitor.2 - 1
        && window.3 >= monitor.3 - 1
}

#[cfg(test)]
mod tests {
    use super::*;
    const DOUBLE: Duration = Duration::from_millis(500);
    #[test]
    fn early_timer_keeps_its_deadline_and_fires_without_release() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((0, 0), now, DOUBLE);
        let early = now + Duration::from_millis(249);
        assert_eq!(gesture.held(early), None);
        assert_eq!(gesture.hold_remaining(early), Some(Duration::from_millis(1)));
        assert_eq!(gesture.held(now + BallGesture::HOLD), Some(BallAction::Station));
        assert_eq!(gesture.hold_remaining(now + BallGesture::HOLD), None);
        assert_eq!(gesture.up((0, 0), now + Duration::from_secs(1)), None);
        gesture.down((0, 0), now + Duration::from_secs(2), DOUBLE);
        gesture.moved((20, 0));
        assert_eq!(gesture.hold_remaining(now + Duration::from_secs(2)), None);
    }

    #[test]
    fn single_and_double_click_have_no_delayed_release_action() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        assert_eq!(gesture.down((10, 10), now, DOUBLE), None);
        assert_eq!(
            gesture.up((10, 10), now + Duration::from_millis(30)),
            Some(BallAction::Main)
        );
        assert_eq!(
            gesture.down((12, 12), now + Duration::from_millis(90), DOUBLE),
            Some(BallAction::Favorites)
        );
        assert_eq!(gesture.up((12, 12), now + Duration::from_millis(120)), None);
        assert_eq!(gesture.held(now + Duration::from_secs(1)), None);
    }
    #[test]
    fn hold_allows_jitter_and_consumes_release() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((10, 10), now, DOUBLE);
        assert!(!gesture.moved((16, 14)));
        assert_eq!(gesture.held(now + Duration::from_millis(249)), None);
        assert_eq!(
            gesture.held(now + BallGesture::HOLD),
            Some(BallAction::Station)
        );
        assert_eq!(gesture.held(now + Duration::from_secs(1)), None);
        assert_eq!(gesture.up((16, 14), now + Duration::from_secs(1)), None);
    }
    #[test]
    fn drag_and_capture_loss_cancel_all_actions() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((0, 0), now, DOUBLE);
        assert!(gesture.moved((20, 0)));
        assert_eq!(gesture.held(now + BallGesture::HOLD), None);
        assert_eq!(gesture.up((20, 0), now + BallGesture::HOLD), None);
        gesture.down((0, 0), now, DOUBLE);
        gesture.cancel();
        assert_eq!(gesture.up((0, 0), now), None);
    }
    #[test]
    fn late_or_distant_second_click_is_a_new_click() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((0, 0), now, DOUBLE);
        gesture.up((0, 0), now);
        assert_eq!(
            gesture.down((30, 30), now + Duration::from_millis(50), DOUBLE),
            None
        );
        gesture.up((30, 30), now + Duration::from_millis(60));
        assert_eq!(
            gesture.down((30, 30), now + Duration::from_secs(1), DOUBLE),
            None
        );
    }
    #[test]
    fn release_handles_a_late_hold_timer() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((0, 0), now, DOUBLE);
        assert_eq!(
            gesture.up((0, 0), now + BallGesture::HOLD),
            Some(BallAction::Station)
        );
    }
    #[test]
    fn release_capture_preserves_the_double_click_candidate() {
        let now = Instant::now();
        let mut gesture = BallGesture::new();
        gesture.down((0, 0), now, DOUBLE);
        gesture.up((0, 0), now);
        gesture.capture_lost();
        assert_eq!(
            gesture.down((0, 0), now + Duration::from_millis(50), DOUBLE),
            Some(BallAction::Favorites)
        );
    }
    #[test]
    fn popup_gate_and_fullscreen_bounds() {
        let gate = PopupMenuGate::new();
        assert!(gate.try_queue());
        assert!(!gate.try_queue());
        gate.finish();
        assert!(gate.try_queue());
        assert!(covers_monitor((-1920, 0, 0, 1080), (-1920, 0, 0, 1080)));
        assert!(!covers_monitor((-1920, 0, 0, 1040), (-1920, 0, 0, 1080)));
    }
}
