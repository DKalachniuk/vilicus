//! Whether a minimized window still views the session it shows.
//!
//! A window that stays minimized stops viewing its session, so the session's output stops
//! flowing to it; restored, it views it again from a fresh snapshot. A short minimize costs
//! nothing: the snapshot, history included, can be large.

use eframe::egui;

/// Seconds a minimized window keeps viewing the session it shows.
pub const KEEP_VIEWING: f64 = 30.0;

#[derive(Default)]
pub struct Minimized {
    /// Since when (seconds on the frame clock) the window is minimized.
    since: Option<f64>,
}

impl Minimized {
    /// Whether the window may view a session now: false once it has been minimized for
    /// [`KEEP_VIEWING`] seconds; true again as soon as it isn't minimized.
    pub fn may_view(&mut self, minimized: bool, now: f64) -> bool {
        if !minimized {
            self.since = None;
            return true;
        }
        let since = *self.since.get_or_insert(now);
        now - since < KEEP_VIEWING
    }

    /// [`Minimized::may_view`] for the window `ctx` is about, at `now` seconds on the caller's
    /// steady clock. Not egui's `i.time`: a minimized window gets only logic passes, which
    /// refresh `i.viewport()` but leave the frame's time (and `i.focused`) where the last
    /// drawn frame left them.
    pub fn check(&mut self, ctx: &egui::Context, now: f64) -> bool {
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.may_view(minimized, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shown_window_views() {
        let mut m = Minimized::default();
        assert!(m.may_view(false, 0.0));
        assert!(m.may_view(false, 1000.0));
    }

    #[test]
    fn views_for_30_seconds_after_minimizing() {
        let mut m = Minimized::default();
        assert!(m.may_view(true, 10.0));
        assert!(m.may_view(true, 39.9));
        assert!(!m.may_view(true, 40.0));
        assert!(!m.may_view(true, 500.0));
    }

    #[test]
    fn restoring_views_again_and_restarts_the_wait() {
        let mut m = Minimized::default();
        m.may_view(true, 10.0);
        assert!(!m.may_view(true, 40.0));
        assert!(m.may_view(false, 41.0));
        assert!(m.may_view(true, 50.0));
        assert!(m.may_view(true, 79.9));
        assert!(!m.may_view(true, 80.0));
    }

    #[test]
    fn quick_minimize_and_restore_never_stops_viewing() {
        let mut m = Minimized::default();
        for (minimized, now) in [
            (true, 0.0),
            (true, 20.0),
            (false, 21.0),
            (true, 22.0),
            (true, 42.0),
            (false, 43.0),
        ] {
            assert!(m.may_view(minimized, now), "at {now}");
        }
    }

    /// Input for one pass of the root window, minimized or not, with egui's clock at `time`.
    fn input(minimized: bool, time: f64) -> egui::RawInput {
        let mut raw = egui::RawInput {
            time: Some(time),
            ..Default::default()
        };
        raw.viewports.get_mut(&raw.viewport_id).unwrap().minimized = Some(minimized);
        raw
    }

    /// A minimized window gets only logic passes, and egui's `i.time` doesn't move in them:
    /// the wait must run on the caller's clock.
    #[test]
    fn a_minimized_window_stops_viewing_in_logic_only_passes() {
        let ctx = egui::Context::default();
        let mut m = Minimized::default();
        ctx.run_ui(input(false, 0.0), |_| {})
            .drop_without_applying_deltas();
        let mut check = |minimized, now| {
            let mut may = None;
            let _ = ctx.run_logic(&input(minimized, now), |ctx| may = Some(m.check(ctx, now)));
            may.unwrap()
        };
        assert!(check(true, 1.0));
        assert!(check(true, 30.9));
        assert!(!check(true, 31.0), "still viewing after 30 s minimized");
        assert!(check(false, 32.0), "not viewing again once restored");
    }

    #[test]
    fn keeps_viewing_for_30_seconds() {
        assert_eq!(KEEP_VIEWING, 30.0);
    }
}
