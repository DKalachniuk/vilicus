//! Automatic resize of the shown session to this window's pane.
//!
//! Only things that happen in this window arm it: the pane's grid changed, another session was
//! selected, or the window regained focus. A size mismatch alone never does, or two focused
//! windows on two computers would resize a session back and forth forever.

use vilicus_client::Uuid;

/// Seconds the grid must stay unchanged before the session is resized.
pub const SETTLE: f64 = 0.25;

/// What one frame knows.
pub struct FitInput {
    /// Seconds on any steady clock.
    pub now: f64,
    /// The pane's grid (cols, rows).
    pub grid: (u16, u16),
    pub selected: Option<(usize, Uuid)>,
    /// The window has OS focus.
    pub focused: bool,
    pub minimized: bool,
    /// The selected session's current size on its machine; `None` if unknown.
    pub session_size: Option<(u16, u16)>,
    /// The session runs and its machine is connected.
    pub resizable: bool,
}

#[derive(Debug, PartialEq)]
pub enum FitStep {
    Idle,
    /// Ask again after this many seconds.
    Wait(f64),
    Resize(u16, u16),
}

/// What the previous frame looked like.
#[derive(Clone, Copy)]
struct Seen {
    grid: (u16, u16),
    selected: Option<(usize, Uuid)>,
    focused: bool,
}

#[derive(Default)]
pub struct AutoFit {
    /// The previous frame's grid, selection and focus; `None` before the first frame.
    last: Option<Seen>,
    armed_at: Option<f64>,
}

impl AutoFit {
    pub fn frame(&mut self, input: &FitInput) -> FitStep {
        if let Some(last) = self.last
            && (last.grid != input.grid
                || last.selected != input.selected
                || (input.focused && !last.focused))
        {
            self.armed_at = Some(input.now);
        }
        self.last = Some(Seen {
            grid: input.grid,
            selected: input.selected,
            focused: input.focused,
        });

        let Some(armed_at) = self.armed_at else {
            return FitStep::Idle;
        };
        let waited = input.now - armed_at;
        if waited < SETTLE {
            return FitStep::Wait(SETTLE - waited);
        }
        if !(input.focused && !input.minimized && input.resizable) {
            self.armed_at = None;
            return FitStep::Idle;
        }
        match input.session_size {
            // The machine's list has not told yet: keep the trigger.
            None => FitStep::Wait(SETTLE),
            Some(size) if size != input.grid => {
                self.armed_at = None;
                FitStep::Resize(input.grid.0, input.grid.1)
            }
            Some(_) => {
                self.armed_at = None;
                FitStep::Idle
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: Uuid = Uuid::nil();

    fn input(now: f64, grid: (u16, u16)) -> FitInput {
        FitInput {
            now,
            grid,
            selected: Some((0, SESSION)),
            focused: true,
            minimized: false,
            session_size: Some((100, 30)),
            resizable: true,
        }
    }

    /// A first frame at t=0 with grid (100, 30), the same as the session: no trigger.
    fn started() -> AutoFit {
        let mut f = AutoFit::default();
        assert_eq!(f.frame(&input(0.0, (100, 30))), FitStep::Idle);
        f
    }

    #[test]
    fn resizes_after_a_grid_change_once_stable() {
        let mut f = started();
        assert!(matches!(f.frame(&input(1.0, (120, 40))), FitStep::Wait(_)));
        assert!(matches!(f.frame(&input(1.1, (120, 40))), FitStep::Wait(_)));
        assert_eq!(f.frame(&input(1.26, (120, 40))), FitStep::Resize(120, 40));
        assert_eq!(f.frame(&input(1.3, (120, 40))), FitStep::Idle);
    }

    #[test]
    fn a_second_change_restarts_the_wait() {
        let mut f = started();
        f.frame(&input(1.0, (120, 40)));
        f.frame(&input(1.2, (130, 40)));
        assert!(matches!(f.frame(&input(1.3, (130, 40))), FitStep::Wait(_)));
        assert_eq!(f.frame(&input(1.46, (130, 40))), FitStep::Resize(130, 40));
    }

    #[test]
    fn selection_and_regained_focus_trigger() {
        let mut f = started();
        let mut other = input(1.0, (100, 30));
        other.selected = Some((1, SESSION));
        other.session_size = Some((80, 24));
        assert!(matches!(f.frame(&other), FitStep::Wait(_)));
        other.now = 1.26;
        assert_eq!(f.frame(&other), FitStep::Resize(100, 30));

        // Focus lost: nothing; regained: armed.
        other.now = 2.0;
        other.focused = false;
        assert_eq!(f.frame(&other), FitStep::Idle);
        other.now = 3.0;
        other.focused = true;
        assert!(matches!(f.frame(&other), FitStep::Wait(_)));
        other.now = 3.26;
        assert_eq!(f.frame(&other), FitStep::Resize(100, 30));
    }

    #[test]
    fn never_from_a_mismatch_alone() {
        let mut f = started();
        for i in 1..=100 {
            let mut x = input(f64::from(i) * 0.1, (100, 30));
            x.session_size = Some((90, 25));
            assert_eq!(f.frame(&x), FitStep::Idle);
        }
    }

    #[test]
    fn not_while_minimized_unfocused_offline_or_exited() {
        let cases: [fn(&mut FitInput); 4] = [
            |x| x.minimized = true,
            |x| x.focused = false,
            |x| x.resizable = false, // offline
            |x| x.resizable = false, // exited
        ];
        for tweak in cases {
            let mut f = started();
            f.frame(&input(1.0, (120, 40)));
            let mut x = input(1.26, (120, 40));
            tweak(&mut x);
            assert_eq!(f.frame(&x), FitStep::Idle);
            // Disarmed: still nothing later, under the same conditions.
            let mut later = input(2.0, (120, 40));
            tweak(&mut later);
            assert_eq!(f.frame(&later), FitStep::Idle);
        }
    }

    #[test]
    fn waits_for_an_unknown_session_size() {
        let mut f = started();
        let mut x = input(1.0, (120, 40));
        x.session_size = None;
        f.frame(&x);
        x.now = 1.3;
        assert!(matches!(f.frame(&x), FitStep::Wait(_)));
        x.now = 5.0;
        assert!(matches!(f.frame(&x), FitStep::Wait(_)));
        x.now = 5.1;
        x.session_size = Some((100, 30));
        assert_eq!(f.frame(&x), FitStep::Resize(120, 40));
    }
}
