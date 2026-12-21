//! Window controls share the terminal tab row, outside its scrolling region.
use eframe::egui::{
    self, pos2, vec2, Context, CursorIcon, PointerButton, Pos2, Rect, ResizeDirection, Sense,
    Stroke, StrokeKind, Ui, ViewportCommand,
};
use xxterm::settings::Scheme;

pub const HEIGHT: f32 = 32.0;
const BUTTON_WIDTH: f32 = 44.0;
const CONTROLS_WIDTH: f32 = 3.0 * BUTTON_WIDTH;
const DRAG_WIDTH: f32 = 48.0;
pub const MIN_ROW_WIDTH: f32 = CONTROLS_WIDTH + DRAG_WIDTH + 60.0;

pub fn tabs_width(width: f32) -> f32 {
    (width - CONTROLS_WIDTH - DRAG_WIDTH).max(0.0)
}

pub fn show(ui: &mut Ui, tabs_end: f32, scheme: &Scheme) {
    let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
    let toggle = ViewportCommand::Maximized(!maximized);
    let top = ui.max_rect().top();
    let left = ui.max_rect().right() - CONTROLS_WIDTH;
    let drag = ui.interact(
        Rect::from_min_max(pos2(tabs_end, top), pos2(left, top + HEIGHT)),
        ui.id().with("window-drag"),
        Sense::click_and_drag(),
    );
    if drag.double_clicked() {
        ui.ctx().send_viewport_cmd(toggle.clone());
    } else if drag.drag_started_by(PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }

    let buttons = [
        ("Minimize", ViewportCommand::Minimized(true)),
        (if maximized { "Restore" } else { "Maximize" }, toggle),
        ("Close", ViewportCommand::Close),
    ];
    for (index, (label, command)) in buttons.into_iter().enumerate() {
        let rect = Rect::from_min_size(
            pos2(left + index as f32 * BUTTON_WIDTH, top),
            vec2(BUTTON_WIDTH, HEIGHT),
        );
        let response = ui
            .interact(rect, ui.id().with(("window", index)), Sense::click())
            .on_hover_text(label);
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
        let painter = ui.painter();
        let mut ink = scheme.ui("muted", scheme.foreground());
        if response.hovered() || response.has_focus() || response.is_pointer_button_down_on() {
            let fill = if command == ViewportCommand::Close {
                scheme.ui("danger", scheme.ansi(1))
            } else {
                scheme.ui("surfaceHover", scheme.ansi(8))
            };
            painter.rect_filled(rect, 0.0, fill);
            ink = if command == ViewportCommand::Close {
                super::button_ink(fill)
            } else {
                scheme.ui("text", scheme.foreground())
            };
        }
        let stroke = Stroke::new(1.0_f32, ink);
        let icon = Rect::from_center_size(rect.center(), vec2(10.0, 10.0));
        match command {
            ViewportCommand::Minimized(_) => {
                painter.hline(icon.x_range(), icon.center().y, stroke);
            }
            ViewportCommand::Maximized(true) => {
                painter.rect_stroke(icon, 0.0, stroke, StrokeKind::Inside);
            }
            ViewportCommand::Maximized(false) => {
                let front =
                    Rect::from_min_max(icon.min + vec2(0.0, 2.0), icon.max - vec2(2.0, 0.0));
                painter.rect_stroke(front, 0.0, stroke, StrokeKind::Inside);
                painter.add(egui::Shape::line(
                    vec![
                        icon.min + vec2(2.5, 2.0),
                        icon.min + vec2(2.5, 0.5),
                        icon.right_top() + vec2(-0.5, 0.5),
                        icon.max - vec2(0.5, 2.5),
                        icon.max - vec2(2.0, 2.5),
                    ],
                    stroke,
                ));
            }
            ViewportCommand::Close => {
                painter.line_segment([icon.left_top(), icon.right_bottom()], stroke);
                painter.line_segment([icon.right_top(), icon.left_bottom()], stroke);
            }
            _ => unreachable!(),
        }
        if response.clicked() {
            ui.ctx().send_viewport_cmd(command);
        }
    }
}

fn resize_at(
    viewport: &egui::ViewportInfo,
    rect: Rect,
    pos: Pos2,
) -> Option<(ResizeDirection, CursorIcon)> {
    use ResizeDirection::*;
    if viewport.maximized == Some(true) || viewport.fullscreen == Some(true) || !rect.contains(pos)
    {
        return None;
    }
    let inner = rect.shrink(4.0);
    let left = pos.x < inner.left();
    let right = pos.x > inner.right();
    let top = pos.y < inner.top();
    let bottom = pos.y > inner.bottom();
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => (NorthWest, CursorIcon::ResizeNwSe),
        (_, true, true, _) => (NorthEast, CursorIcon::ResizeNeSw),
        (true, _, _, true) => (SouthWest, CursorIcon::ResizeNeSw),
        (_, true, _, true) => (SouthEast, CursorIcon::ResizeNwSe),
        (true, ..) => (West, CursorIcon::ResizeHorizontal),
        (_, true, ..) => (East, CursorIcon::ResizeHorizontal),
        (_, _, true, _) => (North, CursorIcon::ResizeVertical),
        (_, _, _, true) => (South, CursorIcon::ResizeVertical),
        _ => return None,
    })
}

// Consume the initial press before a terminal selection or scrollbar drag can start.
pub fn handle_resize(ctx: &Context, input: &mut egui::RawInput) {
    let Some(rect) = input.screen_rect else {
        return;
    };
    let viewport = &input.viewports[&input.viewport_id];
    input.events.retain(|event| {
        if let egui::Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            ..
        } = event
        {
            if let Some((direction, _)) = resize_at(viewport, rect, *pos) {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
                return false;
            }
        }
        true
    });
}

pub fn resize_cursor(ctx: &Context) {
    let hit = ctx.input(|i| {
        if i.pointer.any_down() {
            return None;
        }
        resize_at(i.viewport(), i.content_rect(), i.pointer.hover_pos()?)
    });
    if let Some((_, cursor)) = hit {
        ctx.set_cursor_icon(cursor);
    }
}
