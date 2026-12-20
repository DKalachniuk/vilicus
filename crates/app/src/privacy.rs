//! Window-local project name visibility. The real names stay in the model and in all actions.

use std::{borrow::Cow, collections::HashSet, sync::Arc};

use eframe::egui::{Context, Id, Response, TextEdit, Ui};
use regex::{Regex, RegexBuilder};

#[derive(Clone, Default)]
struct Names {
    known: HashSet<String>,
    pattern: Option<Regex>,
}

fn id() -> Id {
    Id::unique("hidden project names")
}

/// Called after drawing the toggle, before any project text is painted in this frame.
pub fn sync<'a>(ctx: &Context, hidden: bool, names: impl Iterator<Item = &'a str>) {
    if !hidden {
        ctx.data_mut(|d| d.remove::<Arc<Names>>(id()));
        return;
    }
    let mut names_to_hide = ctx
        .data(|d| d.get_temp::<Arc<Names>>(id()))
        .unwrap_or_default();
    let mut changed = false;
    for name in names {
        let name = name.trim();
        if !name.is_empty() && !names_to_hide.known.contains(name) {
            Arc::make_mut(&mut names_to_hide)
                .known
                .insert(name.to_owned());
            changed = true;
        }
    }
    if changed {
        // Prefer the full name when projects share a prefix. Escape names such as C++.
        let mut keys: Vec<_> = names_to_hide.known.iter().collect();
        keys.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let pattern = keys
            .into_iter()
            .map(|key| regex::escape(key))
            .collect::<Vec<_>>()
            .join("|");
        Arc::make_mut(&mut names_to_hide).pattern = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .ok();
    }
    ctx.data_mut(|d| d.insert_temp(id(), names_to_hide));
}

pub fn hidden(ctx: &Context) -> bool {
    ctx.data(|d| d.get_temp::<Arc<Names>>(id()).is_some())
}

fn sensitive(ctx: &Context, value: &str) -> bool {
    ctx.data(|d| d.get_temp::<Arc<Names>>(id()))
        .is_some_and(|names| {
            names
                .pattern
                .as_ref()
                .map_or(!names.known.is_empty(), |p| p.is_match(value))
        })
}

pub fn edit(
    ui: &mut Ui,
    value: &mut String,
    widget: impl for<'a> FnOnce(&'a mut String) -> TextEdit<'a>,
) -> Response {
    let mask = sensitive(ui.ctx(), value);
    let response = ui.add(widget(value).password(mask));
    if response.changed() && !mask && sensitive(ui.ctx(), value) {
        // Pasting or finishing a name must mask it in the frame that handles the edit.
        ui.ctx().request_discard("mask newly edited project name");
    }
    response
}

/// Also cover project names embedded in displayed titles, paths, feed entries and errors.
pub fn text<'a>(ctx: &Context, text: &'a str) -> Cow<'a, str> {
    let Some(names) = ctx.data(|d| d.get_temp::<Arc<Names>>(id())) else {
        return Cow::Borrowed(text);
    };
    match &names.pattern {
        Some(pattern) => match pattern.replace_all(text, "") {
            Cow::Owned(cleaned) => Cow::Owned(cleaned.trim().to_owned()),
            unchanged => unchanged,
        },
        None if names.known.is_empty() => Cow::Borrowed(text),
        None => Cow::Borrowed(""), // pattern exceeded the regex size limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_overlapping_names_from_text_until_names_are_shown_again() {
        let ctx = Context::default();
        sync(&ctx, true, ["Café", "Café Tools", "C++"].into_iter());
        let title = r"C:\CAFÉ Tools\café_api (C++)";
        assert!(sensitive(&ctx, title));
        assert_eq!(text(&ctx, title), r"C:\\_api ()");
        sync(&ctx, true, ["Other", "Café Tools"].into_iter());
        assert_eq!(text(&ctx, " Other and CAFÉ "), "and");
        assert_eq!(text(&ctx, "CAFÉ Tools"), "");
        sync(&ctx, false, std::iter::empty());
        assert_eq!(text(&ctx, title), title);
        assert!(!sensitive(&ctx, title));
    }
}
