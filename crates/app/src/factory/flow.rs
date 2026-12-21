//! Paint the live pipeline in device-independent points. Animation has no side effects.
use super::{LILAC, MINT, RED, safe};
use eframe::egui::{Align2, Color32, FontId, Rect, Sense, Shape, Stroke, Ui, pos2, vec2};
use std::time::Duration;
use vilicus_client::factory::{Item, Phase, Rule};

const AMBER: Color32 = Color32::from_rgb(255, 194, 101);
const QUIET: Color32 = Color32::from_rgb(145, 151, 177);
const TRACK: Color32 = Color32::from_rgb(64, 68, 92);
const BASE: Color32 = Color32::from_rgb(20, 21, 32);

pub(super) fn label(p: Phase) -> &'static str {
    match p {
        Phase::Approval => "Needs approval",
        Phase::Queued => "Queued",
        Phase::Running => "Running",
        Phase::Done => "Completed",
        Phase::Notified => "Notified",
        Phase::Failed => "Failed",
        Phase::Skipped => "Dismissed",
    }
}
pub(super) fn tint(p: Phase) -> Color32 {
    match p {
        Phase::Approval => AMBER,
        Phase::Failed => RED,
        Phase::Done | Phase::Notified => MINT,
        Phase::Skipped => QUIET,
        _ => LILAC,
    }
}

pub(super) enum View<'a> {
    Preview,
    Scan,
    Live(Option<&'a Item>),
}

pub(super) fn draw(ui: &mut Ui, rule: &Rule, view: View<'_>, motion: bool) {
    let mut names = vec!["Watch".to_owned(), "Match".to_owned()];
    names.extend(rule.steps.iter().map(|s| safe(ui, &s.name)));
    names.push("Feed".into());
    let count = names.len();
    let w = ui.available_width();
    let vertical = w / (count as f32) < 78.;
    let (area, _) = ui.allocate_exact_size(
        vec2(
            w,
            if vertical {
                count as f32 * 46. + 22.
            } else {
                133.
            },
        ),
        Sense::hover(),
    );
    if !ui.is_rect_visible(area) {
        return;
    }
    let p = ui.painter_at(area);
    p.rect_filled(area, 12, BASE);
    for x in (10..w as i32).step_by(17) {
        for y in (10..area.height() as i32).step_by(17) {
            p.circle_filled(
                area.min + vec2(x as f32, y as f32),
                0.9,
                Color32::from_gray(46),
            );
        }
    }
    let clock = if motion {
        ui.input(|i| i.time) as f32
    } else {
        0.
    };
    let (index, phase, animated) = match view {
        View::Preview => ((clock * 0.88) as usize % count, Phase::Running, true),
        View::Scan => (0, Phase::Running, true),
        View::Live(None) => (0, Phase::Skipped, false),
        View::Live(Some(i)) => {
            let n = if matches!(i.phase, Phase::Done | Phase::Notified) {
                count - 1
            } else {
                i.stage + 2
            };
            (n.min(count - 1), i.phase, i.phase == Phase::Running)
        }
    };
    let animate = motion && animated;
    if animate {
        ui.ctx().request_repaint_after(Duration::from_millis(32));
    }
    let gap = w / count as f32;
    let at = |n: usize| {
        if vertical {
            area.min + vec2(32., 34. + 46. * n as f32)
        } else {
            area.min + vec2(gap * (n as f32 + 0.5), 52.)
        }
    };
    let active = tint(phase);
    for n in 1..count {
        let a = at(n - 1);
        let b = at(n);
        let dir = (b - a).normalized();
        let a = a + dir * 19.;
        let b = b - dir * 19.;
        let track = if n <= index {
            MINT.gamma_multiply(0.55)
        } else {
            TRACK
        };
        p.line_segment([a, b], Stroke::new(1.6, track));
        if animate && (n == index || (index == 0 && n == 1)) {
            for tail in 0..10 {
                let t = (clock * 0.88 - tail as f32 * 0.022).rem_euclid(1.);
                let f = 1. - tail as f32 / 10.;
                let pos = a.lerp(b, t);
                p.circle_filled(pos, 2.7 * f, active.gamma_multiply(f));
                if tail == 0 {
                    p.circle_filled(pos, 5., active.gamma_multiply(0.20));
                }
            }
        }
    }
    for (n, name) in names.iter().enumerate() {
        let center = at(n);
        let tone = if n < index {
            MINT
        } else if n == index {
            active
        } else {
            QUIET
        };
        if n == index {
            let pulse = if animate {
                (clock * 3.4).sin() * 0.5 + 0.5
            } else {
                0.
            };
            p.circle_filled(center, 25. + pulse * 4., tone.gamma_multiply(0.08));
            p.circle_stroke(
                center,
                21. + pulse * 5.,
                Stroke::new(1., tone.gamma_multiply(0.45 - pulse * 0.25)),
            );
        }
        p.circle_filled(center, 16., BASE);
        p.circle_filled(center, 16., tone.gamma_multiply(0.12));
        p.circle_stroke(center, 16., Stroke::new(1.6, tone));
        let pen = Stroke::new(1.8, tone);
        let xy = |x, y| center + vec2(x, y);
        if n < index || (n == index && matches!(phase, Phase::Done | Phase::Notified)) {
            p.add(Shape::line(
                vec![xy(-6., 0.), xy(-2., 4.), xy(6., -5.)],
                pen,
            ));
        } else if n == index && matches!(phase, Phase::Approval | Phase::Failed) {
            p.line_segment([xy(0., -7.), xy(0., 1.)], pen);
            p.circle_filled(xy(0., 5.), 1.4, tone);
        } else if n == 0 {
            p.circle_stroke(center, 6., pen);
            let theta = if animate && index == 0 {
                clock * 2.6
            } else {
                -0.7
            };
            p.line_segment([center, xy(theta.cos() * 10., theta.sin() * 10.)], pen);
            p.circle_filled(center, 2., tone);
        } else if n == 1 {
            p.add(Shape::closed_line(
                vec![
                    xy(-7., -5.),
                    xy(7., -5.),
                    xy(1.5, 1.),
                    xy(1.5, 5.),
                    xy(-1.5, 7.),
                    xy(-1.5, 1.),
                ],
                pen,
            ));
        } else if n == count - 1 {
            for y in [-5., 0., 5.] {
                p.line_segment([xy(-6., y), xy(if y < 5. { 6. } else { 2. }, y)], pen);
            }
        } else {
            p.text(
                center,
                Align2::CENTER_CENTER,
                (n - 1).to_string(),
                FontId::monospace(14.),
                tone,
            );
        }
        let max = if vertical { w - 78. } else { gap - 6. };
        let shown = if name.is_empty() {
            "Stage"
        } else {
            name.as_str()
        };
        let mut text = shown
            .chars()
            .take((max / 7.).max(3.) as usize)
            .collect::<String>();
        if text.len() < shown.len() {
            text.pop();
            text.push('…');
        }
        let sub = if n == index && matches!(view, View::Live(Some(_))) {
            label(phase).to_string()
        } else if n == 0 {
            format!("{} min", rule.minutes)
        } else if n == 1 {
            "Event".into()
        } else if n == count - 1 {
            "Result".into()
        } else {
            format!("{:?}", rule.steps[n - 2].provider)
        };
        let origin = if vertical { xy(33., -9.) } else { xy(0., 39.) };
        let align = if vertical {
            Align2::LEFT_CENTER
        } else {
            Align2::CENTER_CENTER
        };
        let clip = if vertical {
            area
        } else {
            Rect::from_center_size(
                pos2(center.x, area.center().y),
                vec2(gap - 4., area.height()),
            )
        };
        let text_p = p.with_clip_rect(clip.intersect(p.clip_rect()));
        text_p.text(
            origin,
            align,
            text,
            FontId::proportional(13.),
            if n == index {
                Color32::WHITE
            } else {
                Color32::from_gray(210)
            },
        );
        text_p.text(
            origin + vec2(0., 18.),
            align,
            sub,
            FontId::proportional(11.),
            tone,
        );
    }
}
