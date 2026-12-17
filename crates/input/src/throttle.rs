//! Shortcuts that open or close a screen, panel or window state act on every deliberate press,
//! but a held key repeats them at most once per [`QUIET`], so holding one does not flicker the
//! screen open and shut.

use std::any::TypeId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{Action, App, DispatchPhase, Global, MouseDownEvent, Window, canvas};

use crate::{
    ToggleFullscreen, ToggleLyrics, TogglePowerbar, ToggleQueue, ToggleSidebar,
    ToggleWindowFullscreen,
};

/// How long after a toggle acts a held key's repeats of it are ignored.
const QUIET: Duration = Duration::from_millis(300);

/// When each toggle last acted, kept only while no key was released and no mouse button pressed
/// since, which is what tells a held key's repeat from a new press.
#[derive(Default)]
struct Presses(HashMap<TypeId, Instant>);

impl Global for Presses {}

impl Presses {
    /// Records a press of `toggle` at `now` when it is far enough past the last one, returning
    /// whether it should act.
    fn press(&mut self, toggle: TypeId, now: Instant) -> bool {
        let passes = self
            .0
            .get(&toggle)
            .is_none_or(|last| now.saturating_duration_since(*last) >= QUIET);
        if passes {
            self.0.insert(toggle, now);
        }
        passes
    }

    /// Forgets every toggle's last press, so the next press of any of them is a new one.
    fn release(&mut self) {
        self.0.clear();
    }
}

/// Throttles the toggle shortcuts for everything under an element, which is the window's root.
pub trait Throttle: InteractiveElement + ParentElement + Sized {
    /// Drops a key repeat of fullscreen, lyrics, queue, sidebar, powerbar or window fullscreen that
    /// comes within [`QUIET`] of the last press that acted. Actions carry no repeat flag and run
    /// before key listeners, so a press counts as a repeat when no key went up and no mouse button
    /// went down since that toggle last acted. It listens in the capture phase, so it sees each
    /// press before any view that handles it. Mouse buttons are heard for the whole window, since
    /// a listener on the element misses presses on chrome that occludes it, such as the title bar.
    fn throttle_toggles(self) -> Self {
        self.capture_key_up(|_, _, cx| cx.default_global::<Presses>().release())
            .child(
                canvas(
                    |_, _, _| {},
                    |_, _, window, _| {
                        window.on_mouse_event(|_: &MouseDownEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                cx.default_global::<Presses>().release();
                            }
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
            .capture_action(gate::<ToggleFullscreen>)
            .capture_action(gate::<ToggleLyrics>)
            .capture_action(gate::<ToggleQueue>)
            .capture_action(gate::<ToggleSidebar>)
            .capture_action(gate::<TogglePowerbar>)
            .capture_action(gate::<ToggleWindowFullscreen>)
    }
}

impl<E: InteractiveElement + ParentElement> Throttle for E {}

/// Stops a repeat of `A` that comes too soon after the last press that acted.
fn gate<A: Action>(_: &A, _: &mut Window, cx: &mut App) {
    if !cx
        .default_global::<Presses>()
        .press(TypeId::of::<A>(), Instant::now())
    {
        cx.stop_propagation();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_presses_drop_until_the_quiet_window_ends() {
        let mut presses = Presses::default();
        let toggle = TypeId::of::<ToggleFullscreen>();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);

        assert!(presses.press(toggle, at(0)));
        assert!(!presses.press(toggle, at(32)));
        assert!(!presses.press(toggle, at(299)));
        assert!(presses.press(toggle, at(300)));
        // A dropped press does not push the window out.
        assert!(!presses.press(toggle, at(332)));
        // Another toggle keeps its own clock.
        assert!(presses.press(TypeId::of::<ToggleLyrics>(), at(33)));
    }

    #[test]
    fn every_released_press_acts() {
        let mut presses = Presses::default();
        let toggle = TypeId::of::<ToggleFullscreen>();
        let start = Instant::now();

        // Fast taps, each with its key going up before the next, all go through.
        for ms in [0, 40, 80, 120] {
            assert!(presses.press(toggle, start + Duration::from_millis(ms)));
            presses.release();
        }
    }
}
