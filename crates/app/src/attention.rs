//! What waits for the user, as the window shows it outside the feed: the title, the badge on the
//! taskbar icon and the taskbar flash. Pure: it only builds `ViewportCommand`s.

use std::{collections::HashMap, sync::Arc};

use eframe::egui::{self, UserAttentionType, ViewportCommand};
use vilicus_client::{FeedEntry, NeedsYouState, Uuid};

/// The size of the icon the window gets (the taskbar scales it).
const ICON_SIZE: u32 = 64;

/// Merges each machine's feed while it is borrowed. Any closed copy wins.
#[derive(Default)]
pub struct WaitingEntries {
    open: HashMap<Uuid, bool>,
}

impl WaitingEntries {
    pub fn include<'a>(&mut self, entries: impl IntoIterator<Item = &'a FeedEntry>) {
        for entry in entries {
            if let Some(state) = &entry.needs_you {
                let is_open = *state == NeedsYouState::Open;
                *self.open.entry(entry.id).or_insert(true) &= is_open;
            }
        }
    }

    pub fn count(&self) -> usize {
        self.open.values().filter(|&&open| open).count()
    }
}

/// The window's title for `count` entries waiting for the user.
pub fn title(count: usize) -> String {
    let app = crate::window_title();
    match count {
        0 => app.to_owned(),
        1 => format!("{app} — 1 waiting for you"),
        n => format!("{app} — {n} waiting for you"),
    }
}

/// The badge's text: nothing for 0, `1`..`9`, else `9+`.
pub fn badge_text(count: usize) -> Option<String> {
    match count {
        0 => None,
        1..=9 => Some(count.to_string()),
        _ => Some("9+".to_owned()),
    }
}

/// The taskbar button flashes when more wait than before and the window isn't in front.
pub fn should_flash(before: usize, now: usize, focused: bool) -> bool {
    now > before && !focused
}

/// Remembers the count last shown, so the window is told only about changes.
#[derive(Default)]
pub struct Attention {
    shown: usize,
}

impl Attention {
    /// What to tell the window now that `count` entries wait: nothing while the count stays the
    /// same; else the title and the icon, and a flash when [`should_flash`].
    pub fn commands(&mut self, count: usize, focused: bool) -> Vec<ViewportCommand> {
        let before = std::mem::replace(&mut self.shown, count);
        if before == count {
            return Vec::new();
        }
        let icon = egui::IconData {
            rgba: vilicus_helper::icon::rgba_badged(ICON_SIZE, count),
            width: ICON_SIZE,
            height: ICON_SIZE,
        };
        let mut commands = vec![
            ViewportCommand::Title(title(count)),
            ViewportCommand::Icon(Some(Arc::new(icon))),
        ];
        if should_flash(before, count, focused) {
            commands.push(ViewportCommand::RequestUserAttention(
                UserAttentionType::Informational,
            ));
        }
        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vilicus_client::{FeedAuthor, FeedEntry, FeedKind, NeedsYouState, Uuid};

    fn entry(n: u128, at: u64, kind: FeedKind, state: Option<NeedsYouState>) -> FeedEntry {
        FeedEntry {
            id: Uuid::from_u128(n),
            at,
            project: None,
            author: FeedAuthor::Root,
            kind,
            text: format!("entry {n}"),
            task: None,
            links: vec![],
            session: None,
            needs_you: state,
        }
    }

    fn open(n: u128, at: u64) -> FeedEntry {
        entry(n, at, FeedKind::NeedsYou, Some(NeedsYouState::Open))
    }

    #[test]
    fn titles() {
        assert_eq!(title(0), "Vilicus");
        assert_eq!(title(1), "Vilicus — 1 waiting for you");
        assert_eq!(title(3), "Vilicus — 3 waiting for you");
    }

    #[test]
    fn badges() {
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(1).as_deref(), Some("1"));
        assert_eq!(badge_text(9).as_deref(), Some("9"));
        assert_eq!(badge_text(10).as_deref(), Some("9+"));
    }

    #[test]
    fn flash_only_on_a_rise_out_of_focus() {
        assert!(should_flash(0, 1, false));
        assert!(should_flash(2, 3, false));
        assert!(!should_flash(0, 1, true), "the window is in front");
        assert!(!should_flash(3, 2, false), "a fall");
        assert!(!should_flash(2, 2, false), "no change");
    }

    #[test]
    fn commands_only_on_change() {
        let mut a = Attention::default();
        // Nothing waits and nothing did: nothing to say.
        assert!(a.commands(0, false).is_empty());
        let rise = a.commands(2, false);
        assert_eq!(rise.len(), 3, "{rise:?}");
        assert!(
            matches!(&rise[0], egui::ViewportCommand::Title(t) if t == "Vilicus — 2 waiting for you")
        );
        assert!(matches!(&rise[1], egui::ViewportCommand::Icon(Some(_))));
        assert!(matches!(
            &rise[2],
            egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational)
        ));
        // The same count: nothing, focused or not.
        assert!(a.commands(2, false).is_empty());
        assert!(a.commands(2, true).is_empty());
        // A fall: title and icon, no flash.
        let fall = a.commands(1, false);
        assert_eq!(fall.len(), 2, "{fall:?}");
        // A rise while the window is in front: no flash.
        let rise = a.commands(2, true);
        assert_eq!(rise.len(), 2, "{rise:?}");
        // Back to nothing: the plain title.
        let none = a.commands(0, true);
        assert!(matches!(&none[0], egui::ViewportCommand::Title(t) if t == "Vilicus"));
    }

    #[test]
    fn open_needs_you_dedups_across_machines() {
        let answered = entry(
            9,
            5,
            FeedKind::NeedsYou,
            Some(NeedsYouState::Answered {
                reply: "ok".into(),
                at: 6,
            }),
        );
        let done = entry(8, 1, FeedKind::Done, None);
        let a = vec![open(1, 30), open(2, 10), answered, done];
        // Machine 1 holds a copy of entry 1 and one of its own.
        let b = vec![open(1, 30), open(3, 20)];
        let mut waiting = WaitingEntries::default();
        waiting.include(&a);
        waiting.include(&b);
        assert_eq!(waiting.count(), 3);
    }

    #[test]
    fn a_closed_copy_wins_over_an_open_one() {
        let dismissed = entry(
            1,
            30,
            FeedKind::NeedsYou,
            Some(NeedsYouState::Dismissed { at: 40 }),
        );
        let a = [open(1, 30), open(2, 10)];
        let b = [dismissed];
        // Either order of the copies.
        for feeds in [[&a[..], &b[..]], [&b[..], &a[..]]] {
            let mut waiting = WaitingEntries::default();
            for entries in feeds {
                waiting.include(entries);
            }
            assert_eq!(waiting.count(), 1);
        }
    }
}
