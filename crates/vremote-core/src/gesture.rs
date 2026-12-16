//! Deterministic, time-driven button gesture state machine (`tap`, `double_tap`,
//! `hold`, and two-button `chord` combinations such as `home+right`).

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::profile::{Binding, GestureKind};

/// Timing parameters for gesture recognition (milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GestureTiming {
    pub double_tap_ms: u64,
    pub hold_ms: u64,
    pub chord_window_ms: u64,
}

impl Default for GestureTiming {
    fn default() -> Self {
        Self {
            double_tap_ms: 280,
            hold_ms: 400,
            chord_window_ms: 80,
        }
    }
}

/// Logical gesture event emitted by [`GestureFsm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GestureEvent {
    /// Canonical target (`"voice"` or `"home+right"`).
    pub target: String,
    pub kind: GestureKind,
}

#[derive(Debug, Clone)]
struct ActivePress {
    pressed_at_ms: u64,
    hold_fired: bool,
    consumed_by_chord: bool,
}

#[derive(Debug, Clone)]
struct PendingTap {
    deadline_ms: u64,
}

/// Pure gesture state machine driven by millisecond timestamps.
#[derive(Debug, Clone)]
pub struct GestureFsm {
    timing: GestureTiming,
    double_tap_targets: HashSet<String>,
    chord_targets: HashMap<BTreeSet<String>, String>,
    active: HashMap<String, ActivePress>,
    pending_taps: HashMap<String, PendingTap>,
}

impl GestureFsm {
    /// Build a new state machine configured for the active bindings.
    /// Buttons without a `double_tap` binding emit `tap` immediately on release
    /// with zero extra latency.
    pub fn new(timing: GestureTiming, bindings: &[Binding]) -> Self {
        let mut double_tap_targets = HashSet::new();
        let mut chord_targets = HashMap::new();

        for b in bindings {
            if b.gesture == GestureKind::DoubleTap {
                double_tap_targets.insert(b.on.clone());
            }
            if b.on.contains('+') {
                let key: BTreeSet<String> = b.on.split('+').map(ToOwned::to_owned).collect();
                chord_targets.insert(key, b.on.clone());
            }
        }

        Self {
            timing,
            double_tap_targets,
            chord_targets,
            active: HashMap::new(),
            pending_taps: HashMap::new(),
        }
    }

    /// Feed a physical button press (`down = true`) or release (`down = false`).
    pub fn on_button(&mut self, button_id: &str, down: bool, now_ms: u64) -> Vec<GestureEvent> {
        let mut events = self.poll_timeouts(now_ms);
        if down {
            self.handle_press(button_id, now_ms, &mut events);
        } else {
            self.handle_release(button_id, now_ms, &mut events);
        }
        events
    }

    /// Advance timers (fires `hold` and expired `tap` events).
    pub fn poll_timeouts(&mut self, now_ms: u64) -> Vec<GestureEvent> {
        let mut events = Vec::new();

        for (btn, state) in &mut self.active {
            if !state.hold_fired
                && !state.consumed_by_chord
                && now_ms.saturating_sub(state.pressed_at_ms) >= self.timing.hold_ms
            {
                state.hold_fired = true;
                events.push(GestureEvent {
                    target: btn.clone(),
                    kind: GestureKind::Hold,
                });
            }
        }

        let expired: Vec<String> = self
            .pending_taps
            .iter()
            .filter(|(_, p)| now_ms >= p.deadline_ms)
            .map(|(btn, _)| btn.clone())
            .collect();

        for btn in expired {
            self.pending_taps.remove(&btn);
            events.push(GestureEvent {
                target: btn,
                kind: GestureKind::Tap,
            });
        }

        events
    }

    /// Return the earliest timestamp (in ms) when [`Self::poll_timeouts`] needs to run next.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        let hold_deadline = self
            .active
            .values()
            .filter(|s| !s.hold_fired && !s.consumed_by_chord)
            .map(|s| s.pressed_at_ms.saturating_add(self.timing.hold_ms))
            .min();

        let tap_deadline = self.pending_taps.values().map(|p| p.deadline_ms).min();

        match (hold_deadline, tap_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn handle_press(&mut self, button_id: &str, now_ms: u64, events: &mut Vec<GestureEvent>) {
        if self.active.contains_key(button_id) {
            return;
        }

        self.active.insert(
            button_id.to_owned(),
            ActivePress {
                pressed_at_ms: now_ms,
                hold_fired: false,
                consumed_by_chord: false,
            },
        );

        let pressed_keys: BTreeSet<String> = self.active.keys().cloned().collect();
        if pressed_keys.len() < 2 {
            return;
        }

        if let Some(chord_name) = self.chord_targets.get(&pressed_keys).cloned() {
            let earliest = self
                .active
                .values()
                .map(|s| s.pressed_at_ms)
                .min()
                .unwrap_or(now_ms);
            let within_window = now_ms.saturating_sub(earliest) <= self.timing.chord_window_ms
                || self.active.values().any(|s| !s.hold_fired);

            if within_window {
                for state in self.active.values_mut() {
                    state.consumed_by_chord = true;
                }
                for key in &pressed_keys {
                    self.pending_taps.remove(key);
                }
                events.push(GestureEvent {
                    target: chord_name,
                    kind: GestureKind::Tap,
                });
            }
        }
    }

    fn handle_release(&mut self, button_id: &str, now_ms: u64, events: &mut Vec<GestureEvent>) {
        let Some(state) = self.active.remove(button_id) else {
            return;
        };

        if state.hold_fired || state.consumed_by_chord {
            return;
        }

        if self.pending_taps.remove(button_id).is_some() {
            events.push(GestureEvent {
                target: button_id.to_owned(),
                kind: GestureKind::DoubleTap,
            });
            return;
        }

        if self.double_tap_targets.contains(button_id) {
            self.pending_taps.insert(
                button_id.to_owned(),
                PendingTap {
                    deadline_ms: now_ms.saturating_add(self.timing.double_tap_ms),
                },
            );
        } else {
            events.push(GestureEvent {
                target: button_id.to_owned(),
                kind: GestureKind::Tap,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Action;

    fn sample_bindings() -> Vec<Binding> {
        vec![
            Binding {
                on: "voice".into(),
                gesture: GestureKind::DoubleTap,
                action: Action::None,
            },
            Binding {
                on: "voice".into(),
                gesture: GestureKind::Hold,
                action: Action::None,
            },
            Binding {
                on: "home+right".into(),
                gesture: GestureKind::Tap,
                action: Action::None,
            },
        ]
    }

    #[test]
    fn emits_immediate_tap_when_no_double_tap_configured() {
        let mut fsm = GestureFsm::new(GestureTiming::default(), &sample_bindings());
        assert!(fsm.on_button("ok", true, 100).is_empty());
        let events = fsm.on_button("ok", false, 150);
        assert_eq!(
            events,
            vec![GestureEvent {
                target: "ok".into(),
                kind: GestureKind::Tap,
            }]
        );
    }

    #[test]
    fn distinguishes_single_tap_double_tap_and_hold() {
        let mut fsm = GestureFsm::new(GestureTiming::default(), &sample_bindings());

        // Double tap within 280ms
        assert!(fsm.on_button("voice", true, 0).is_empty());
        assert!(fsm.on_button("voice", false, 60).is_empty());
        assert_eq!(fsm.next_deadline_ms(), Some(340));
        assert!(fsm.on_button("voice", true, 150).is_empty());
        let dbl = fsm.on_button("voice", false, 200);
        assert_eq!(
            dbl,
            vec![GestureEvent {
                target: "voice".into(),
                kind: GestureKind::DoubleTap,
            }]
        );

        // Hold >= 400ms
        assert!(fsm.on_button("voice", true, 1000).is_empty());
        assert_eq!(fsm.next_deadline_ms(), Some(1400));
        let hold = fsm.poll_timeouts(1400);
        assert_eq!(
            hold,
            vec![GestureEvent {
                target: "voice".into(),
                kind: GestureKind::Hold,
            }]
        );
        // Release after hold must not emit tap
        assert!(fsm.on_button("voice", false, 1600).is_empty());
    }

    #[test]
    fn recognizes_chord_and_suppresses_individual_taps() {
        let mut fsm = GestureFsm::new(GestureTiming::default(), &sample_bindings());
        assert!(fsm.on_button("home", true, 100).is_empty());
        let chord = fsm.on_button("right", true, 130);
        assert_eq!(
            chord,
            vec![GestureEvent {
                target: "home+right".into(),
                kind: GestureKind::Tap,
            }]
        );
        assert!(fsm.on_button("right", false, 200).is_empty());
        assert!(fsm.on_button("home", false, 220).is_empty());
    }
}
