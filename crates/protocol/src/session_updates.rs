//! `session_updates`: what changed in a helper's session list, instead of the whole list.

use crate::{SessionInfo, Uuid};

/// What `new` changed from `old`: the sessions that are new or differ (whole, in `new`'s
/// order), and the ids no longer listed (in `old`'s order). Both empty if nothing changed.
pub fn session_changes(old: &[SessionInfo], new: &[SessionInfo]) -> (Vec<SessionInfo>, Vec<Uuid>) {
    let changed = new
        .iter()
        .filter(|s| old.iter().find(|o| o.id == s.id) != Some(*s))
        .cloned()
        .collect();
    let gone = old
        .iter()
        .filter(|o| !new.iter().any(|s| s.id == o.id))
        .map(|o| o.id)
        .collect();
    (changed, gone)
}

/// Applies a `session_updates` to `list`: removes `gone`, then replaces each of `changed` by
/// id where it is listed and appends the rest. The sessions that stay keep their order.
pub fn apply_session_changes(
    list: &mut Vec<SessionInfo>,
    changed: Vec<SessionInfo>,
    gone: &[Uuid],
) {
    list.retain(|s| !gone.contains(&s.id));
    for session in changed {
        match list.iter_mut().find(|s| s.id == session.id) {
            Some(listed) => *listed = session,
            None => list.push(session),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionStatus;

    fn info(n: u128, title: &str) -> SessionInfo {
        SessionInfo {
            busy: None,
            id: Uuid::from_u128(n),
            command: String::new(),
            cwd: String::new(),
            title: title.into(),
            started_at: n as u64,
            status: SessionStatus::Running,
            cols: 80,
            rows: 24,
            project: None,
            task: None,
            claude: None,
            codex: None,
        }
    }

    fn by_id(mut list: Vec<SessionInfo>) -> Vec<SessionInfo> {
        list.sort_by_key(|s| s.id);
        list
    }

    #[test]
    fn no_changes_between_equal_lists() {
        let (a, b) = (info(1, "a"), info(2, "b"));
        assert_eq!(
            session_changes(&[a.clone(), b.clone()], &[b, a]),
            (vec![], vec![])
        );
    }

    #[test]
    fn added_changed_and_gone() {
        let (a, b, c, d) = (info(1, "a"), info(2, "b"), info(3, "c"), info(4, "d"));
        let b2 = info(2, "b2");
        assert_eq!(
            session_changes(&[a.clone(), b, c.clone()], &[a, b2.clone(), d.clone()]),
            (vec![b2, d], vec![c.id])
        );
    }

    #[test]
    fn replaced_sessions() {
        // A client behind by a close and a spawn gets both in one update.
        let (a, b) = (info(1, "a"), info(2, "b"));
        assert_eq!(
            session_changes(std::slice::from_ref(&a), std::slice::from_ref(&b)),
            (vec![b], vec![a.id])
        );
    }

    #[test]
    fn applying_the_changes_gives_the_new_list() {
        let (a, b, c) = (info(1, "a"), info(2, "b"), info(3, "c"));
        let c2 = info(3, "c2");
        let pairs = [
            (vec![], vec![a.clone(), b.clone()]),
            (vec![a.clone(), b.clone()], vec![]),
            (vec![a.clone(), b.clone(), c], vec![c2, a.clone()]),
            (vec![a.clone()], vec![a.clone()]),
            (vec![a], vec![b]),
        ];
        for (old, new) in pairs {
            let (changed, gone) = session_changes(&old, &new);
            let mut list = old.clone();
            apply_session_changes(&mut list, changed, &gone);
            assert_eq!(by_id(list), by_id(new.clone()), "from {old:?}");
        }
    }

    #[test]
    fn applying_keeps_the_order_of_the_sessions_that_stay() {
        let (a, b, c) = (info(1, "a"), info(2, "b"), info(3, "c"));
        let mut list = vec![c.clone(), a.clone(), b.clone()];
        let a2 = info(1, "a2");
        apply_session_changes(&mut list, vec![a2.clone(), info(4, "d")], &[b.id]);
        assert_eq!(list, [c, a2, info(4, "d")]);
    }
}
