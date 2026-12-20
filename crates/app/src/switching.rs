//! Recently viewed sessions in this window. A client rebuild resets machine indices.

use eframe::egui::{Event, Key, RawInput};
use vilicus_client::Uuid;

#[cfg(windows)]
pub mod windows_tabs;

type Session = (usize, Uuid);

#[derive(Default)]
pub struct History {
    order: Vec<Session>,
    // While Ctrl stays down, keep the order fixed and only move the cursor.
    cycling: Option<Session>,
}

impl History {
    pub fn sync(&mut self, selected: Option<Session>, mut exists: impl FnMut(Session) -> bool) {
        self.order.retain(|&s| exists(s));
        self.visit(selected);
    }

    fn visit(&mut self, selected: Option<Session>) {
        if self.cycling == selected {
            return;
        }
        self.cycling = None;
        if let Some(target) = selected
            && self.order.first() != Some(&target)
        {
            self.order.retain(|&s| s != target);
            self.order.insert(0, target);
        }
    }

    fn finish_cycle(&mut self) {
        let target = self.cycling.take();
        self.visit(target);
    }

    /// Take Ctrl+Tab before egui moves focus or the terminal writes a tab to the shell.
    pub fn keyboard(&mut self, input: &mut RawInput, selected: Option<Session>) -> Option<Session> {
        if !input.focused {
            self.finish_cycle();
            return None;
        }
        let mut target = None;
        input.events.retain(|event| {
            match event {
                Event::ModifiersChanged(m) if !m.ctrl => self.finish_cycle(),
                Event::WindowFocused(false) => self.finish_cycle(),
                Event::Key {
                    key: Key::Tab,
                    pressed: true,
                    modifiers: m,
                    ..
                } if m.ctrl && !m.alt && !m.shift && !m.mac_cmd => {
                    if !self.order.is_empty() {
                        let current = target.or(selected);
                        let next = self
                            .order
                            .iter()
                            .position(|&s| Some(s) == current)
                            .map_or(0, |i| (i + 1) % self.order.len());
                        target = Some(self.order[next]);
                        self.cycling = target;
                    }
                    return false;
                }
                _ => {}
            }
            true
        });
        target
    }

    /// Windows represents the active tab with the window itself.
    #[cfg(any(windows, test))]
    fn recent(&self, selected: Option<Session>) -> impl Iterator<Item = Session> + '_ {
        selected.into_iter().chain(
            self.order
                .iter()
                .copied()
                .filter(move |&s| Some(s) != selected)
                .take(3),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::Modifiers;

    fn tab(modifiers: Modifiers) -> Event {
        Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn input(events: Vec<Event>) -> RawInput {
        RawInput {
            focused: true,
            events,
            ..Default::default()
        }
    }

    #[test]
    fn held_ctrl_walks_history_then_release_makes_the_next_press_toggle() {
        let mut history = History::default();
        let [a, b, c] = [(0, Uuid::nil()), (1, Uuid::nil()), (0, Uuid::from_u128(1))];
        for target in [a, b, c, b] {
            history.visit(Some(target));
        }
        let press = || input(vec![tab(Modifiers::CTRL)]);
        let mut first = press();
        assert_eq!(history.keyboard(&mut first, Some(b)), Some(c));
        assert!(first.events.is_empty());
        history.visit(Some(c));
        assert_eq!(history.keyboard(&mut press(), Some(c)), Some(a));
        history.visit(Some(a));
        let mut release = input(vec![Event::ModifiersChanged(Modifiers::NONE)]);
        assert_eq!(history.keyboard(&mut release, Some(a)), None);
        assert_eq!(history.order, [a, b, c]);
        assert_eq!(history.keyboard(&mut press(), Some(a)), Some(b));
        history.keyboard(&mut input(vec![Event::WindowFocused(false)]), Some(b));
        assert_eq!(history.keyboard(&mut press(), Some(b)), Some(a));
    }

    #[test]
    fn closed_sessions_are_skipped_and_the_feed_returns_to_the_last_selection() {
        let mut history = History::default();
        let mut key = input(vec![tab(Modifiers::CTRL)]);
        assert_eq!(history.keyboard(&mut key, None), None);
        let targets = [0, 1, 2, 3, 4, 5].map(|m| (m, Uuid::nil()));
        for target in targets {
            history.visit(Some(target));
        }
        history.sync(Some(targets[5]), |s| s != targets[4]);
        assert_eq!(
            history.recent(Some(targets[5])).collect::<Vec<_>>(),
            [targets[5], targets[3], targets[2], targets[1]]
        );
        history.sync(None, |s| s != targets[5]);
        let mut key = input(vec![tab(Modifiers::CTRL)]);
        assert_eq!(history.keyboard(&mut key, None), Some(targets[3]));
    }

    #[test]
    fn terminal_tabs_and_unfocused_input_pass_through() {
        let mut history = History::default();
        history.visit(Some((0, Uuid::nil())));
        let events = vec![
            tab(Modifiers::NONE),
            tab(Modifiers::SHIFT),
            tab(Modifiers::ALT),
        ];
        let mut keys = input(events.clone());
        assert_eq!(history.keyboard(&mut keys, None), None);
        assert_eq!(keys.events, events);
        keys.focused = false;
        keys.events.push(tab(Modifiers::CTRL));
        assert_eq!(history.keyboard(&mut keys, None), None);
        assert_eq!(keys.events.len(), 4);
    }
}
