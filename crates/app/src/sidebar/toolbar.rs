use eframe::egui::{
    Button, Color32, Response, Stroke, Ui,
    epaint::{CubicBezierShape, QuadraticBezierShape},
    vec2,
};

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Performance,
    ProjectNames { hidden: bool },
    Reload,
}

impl Icon {
    pub(super) fn button(self, ui: &mut Ui) -> Response {
        let (name, hint) = match self {
            Self::Performance => ("Performance", "Performance on this PC"),
            Self::ProjectNames { hidden: false } => (
                "Hide project names",
                "Hide project names in this window. Terminal output stays visible.",
            ),
            Self::ProjectNames { hidden: true } => (
                "Show project names",
                "Show project names in this window. Terminal output stays visible.",
            ),
            Self::Reload => ("Reload", "Reload machines.toml and reconnect"),
        };
        let mut button = Button::new("").small().min_size(vec2(24.0, 24.0));
        if let Self::ProjectNames { hidden } = self {
            button = button.selected(hidden);
        }
        let response = ui.add(button).accessible_name(name);
        let center = response.rect.center();
        let p = |x, y| center + vec2(x, y);
        let stroke = Stroke::new(1.5, ui.style().interact(&response).fg_stroke.color);
        let painter = ui.painter();
        match self {
            Self::Performance => {
                for (x, top) in [(-5.0, 1.0), (0.0, -2.0), (5.0, -6.0)] {
                    painter.line_segment([p(x, top), p(x, 6.0)], Stroke::new(2.5, stroke.color));
                }
            }
            Self::ProjectNames { hidden } => {
                for height in [-9.0, 9.0] {
                    painter.add(QuadraticBezierShape::from_points_stroke(
                        [p(-7.0, 0.0), p(0.0, height), p(7.0, 0.0)],
                        false,
                        Color32::TRANSPARENT,
                        stroke,
                    ));
                }
                painter.circle_filled(center, 1.8, stroke.color);
                if hidden {
                    painter.line_segment([p(-6.0, -6.0), p(6.0, 6.0)], stroke);
                }
            }
            Self::Reload => {
                for curve in [
                    [p(5.2, 3.0), p(2.0, 9.0), p(-6.0, 6.0), p(-6.0, 0.0)],
                    [p(-6.0, 0.0), p(-6.0, -6.8), p(1.5, -8.2), p(4.5, -4.0)],
                ] {
                    painter.add(CubicBezierShape::from_points_stroke(
                        curve,
                        false,
                        Color32::TRANSPARENT,
                        stroke,
                    ));
                }
                painter.line_segment([p(4.5, -8.0), p(4.5, -4.0)], stroke);
                painter.line_segment([p(4.5, -4.0), p(0.5, -4.0)], stroke);
            }
        }
        response.on_hover_text(hint)
    }
}
