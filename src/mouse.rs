//! Xterm mouse encoding for interactive applications such as tmux.
use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    None,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press,
    Release,
    Motion,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// Cell coordinates are one-based; pixel coordinates are zero-based, as in xterm.js.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub col: u16,
    pub row: u16,
    pub x: u32,
    pub y: u32,
}

/// Accumulate fractional trackpad movement like xterm's mouse service. One
/// qualifying wheel event generates one report or alternate-screen arrow.
#[derive(Default)]
pub struct WheelTracker {
    partial: f32,
}
impl WheelTracker {
    pub fn consume(
        &mut self,
        delta: f32,
        unit: eframe::egui::MouseWheelUnit,
        cell_height: f32,
        rows: u16,
        modifiers: Modifiers,
    ) -> bool {
        if delta == 0.0 || modifiers.shift || !delta.is_finite() {
            return false;
        }
        let sensitivity = if modifiers.alt || modifiers.ctrl {
            5.0
        } else {
            1.0
        };
        let mut amount = delta * sensitivity;
        match unit {
            eframe::egui::MouseWheelUnit::Point => {
                if !cell_height.is_finite() || cell_height <= 0.0 {
                    return false;
                }
                amount /= cell_height;
                if delta.abs() < 50.0 {
                    amount *= 0.3;
                }
                self.partial += amount;
                let whole = self.partial.trunc();
                self.partial %= 1.0;
                whole != 0.0
            }
            eframe::egui::MouseWheelUnit::Line => amount != 0.0,
            eframe::egui::MouseWheelUnit::Page => amount * f32::from(rows) != 0.0,
        }
    }
}

/// Accumulates sub-cell viewport wheel movement rather than dropping it per frame.
#[derive(Default)]
pub struct HistoryWheel {
    partial: f64,
}
impl HistoryWheel {
    pub fn reset(&mut self) {
        self.partial = 0.0;
    }

    pub fn lines(
        &mut self,
        delta: f32,
        unit: eframe::egui::MouseWheelUnit,
        cell_height: f32,
        rows: u16,
        modifiers: Modifiers,
    ) -> i32 {
        if !delta.is_finite() || !cell_height.is_finite() || cell_height <= 0.0 || delta == 0.0 {
            return 0;
        }
        // xterm's viewport uses a 50px wheel step. Modern browser pixel
        // deltas are normalized by 40 before the same 50px multiplier.
        let pixels = match unit {
            eframe::egui::MouseWheelUnit::Point => f64::from(delta) * 1.25,
            eframe::egui::MouseWheelUnit::Line => f64::from(delta) * 50.0,
            eframe::egui::MouseWheelUnit::Page => {
                f64::from(delta) * f64::from(rows) * f64::from(cell_height)
            }
        } * if modifiers.alt { 5.0 } else { 1.0 };
        let amount = self.partial + pixels / f64::from(cell_height);
        let whole = amount
            .round()
            .clamp(f64::from(i32::MIN), f64::from(i32::MAX));
        self.partial = amount - whole;
        whole as i32
    }
}

pub fn encode(
    mode: TermMode,
    button: Button,
    action: Action,
    position: Position,
    mut modifiers: Modifiers,
) -> Option<Vec<u8>> {
    if !mode.intersects(TermMode::MOUSE_MODE) || position.col == 0 || position.row == 0 {
        return None;
    }
    if mode.contains(TermMode::MOUSE_X10) {
        if action != Action::Press
            || matches!(button, Button::WheelUp | Button::WheelDown | Button::None)
        {
            return None;
        }
        modifiers = Modifiers::default();
    }
    if button == Button::None && action != Action::Motion {
        return None;
    }
    if matches!(button, Button::WheelUp | Button::WheelDown) && action != Action::Press {
        return None;
    }
    if action == Action::Motion
        && !(mode.contains(TermMode::MOUSE_MOTION)
            || (mode.contains(TermMode::MOUSE_DRAG) && button != Button::None))
    {
        return None;
    }
    let mut code = match button {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
        Button::None => 3,
        Button::WheelUp => 64,
        Button::WheelDown => 65,
    };
    let sgr = mode.intersects(TermMode::SGR_MOUSE | TermMode::SGR_PIXEL_MOUSE);
    if action == Action::Release && !sgr {
        code = 3;
    }
    if action == Action::Motion {
        code += 32;
    }
    if modifiers.shift {
        code += 4;
    }
    if modifiers.alt {
        code += 8;
    }
    if modifiers.ctrl {
        code += 16;
    }
    if sgr {
        let suffix = if action == Action::Release { 'm' } else { 'M' };
        let (x, y) = if mode.contains(TermMode::SGR_PIXEL_MOUSE) {
            (position.x, position.y)
        } else {
            (u32::from(position.col), u32::from(position.row))
        };
        return Some(format!("\x1b[<{code};{x};{y}{suffix}").into_bytes());
    }
    let mut result = b"\x1b[M".to_vec();
    for value in [
        code + 32,
        u32::from(position.col) + 32,
        u32::from(position.row) + 32,
    ] {
        if value <= 255 {
            result.push(value as u8);
        } else {
            return None;
        }
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn pos(col: u16, row: u16) -> Position {
        Position {
            col,
            row,
            x: 0,
            y: 0,
        }
    }
    #[test]
    fn sgr_click_drag_release_and_wheel() {
        let mode = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        let m = Modifiers::default();
        assert_eq!(
            encode(mode, Button::Left, Action::Press, pos(10, 5), m).unwrap(),
            b"\x1b[<0;10;5M"
        );
        assert_eq!(
            encode(mode, Button::Left, Action::Motion, pos(11, 5), m).unwrap(),
            b"\x1b[<32;11;5M"
        );
        assert_eq!(
            encode(mode, Button::Left, Action::Release, pos(11, 5), m).unwrap(),
            b"\x1b[<0;11;5m"
        );
        assert_eq!(
            encode(mode, Button::WheelUp, Action::Press, pos(10, 5), m).unwrap(),
            b"\x1b[<64;10;5M"
        );
        assert!(encode(mode, Button::None, Action::Motion, pos(11, 5), m).is_none());
    }

    #[test]
    fn legacy_release_modifiers_and_coordinate_limit() {
        let mode = TermMode::MOUSE_REPORT_CLICK;
        let m = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(
            encode(mode, Button::Middle, Action::Press, pos(2, 3), m).unwrap(),
            b"\x1b[M1\"#"
        );
        assert_eq!(
            encode(mode, Button::Middle, Action::Release, pos(2, 3), m).unwrap(),
            b"\x1b[M3\"#"
        );
        assert!(encode(mode, Button::Left, Action::Press, pos(224, 1), m).is_none());
        assert!(encode(TermMode::NONE, Button::Left, Action::Press, pos(1, 1), m).is_none());
    }

    #[test]
    fn x10_only_reports_unmodified_button_presses() {
        let mode = TermMode::MOUSE_X10;
        let modifiers = Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
        };
        assert_eq!(
            encode(mode, Button::Right, Action::Press, pos(2, 3), modifiers).unwrap(),
            b"\x1b[M\"\"#"
        );
        assert!(encode(mode, Button::Right, Action::Release, pos(2, 3), modifiers).is_none());
        assert!(encode(mode, Button::Right, Action::Motion, pos(2, 3), modifiers).is_none());
        assert!(encode(mode, Button::WheelUp, Action::Press, pos(2, 3), modifiers).is_none());
    }

    #[test]
    fn sgr_pixel_reports_use_zero_based_pixels_and_release_suffix() {
        let mode = TermMode::MOUSE_MOTION | TermMode::SGR_PIXEL_MOUSE;
        let position = Position {
            col: 2,
            row: 3,
            x: 17,
            y: 42,
        };
        assert_eq!(
            encode(
                mode,
                Button::Left,
                Action::Press,
                position,
                Modifiers::default()
            )
            .unwrap(),
            b"\x1b[<0;17;42M"
        );
        assert_eq!(
            encode(
                mode,
                Button::Left,
                Action::Release,
                position,
                Modifiers::default()
            )
            .unwrap(),
            b"\x1b[<0;17;42m"
        );
        assert_eq!(
            encode(
                mode,
                Button::None,
                Action::Motion,
                Position {
                    x: 0,
                    y: 0,
                    ..position
                },
                Modifiers::default()
            )
            .unwrap(),
            b"\x1b[<35;0;0M"
        );
    }
    #[test]
    fn history_wheel_accumulates_fractional_motion_and_fast_scroll() {
        use eframe::egui::MouseWheelUnit;
        let mut wheel = HistoryWheel::default();
        let plain = Modifiers::default();
        let steps: i32 = (0..4)
            .map(|_| wheel.lines(3.0, MouseWheelUnit::Point, 16.0, 24, plain))
            .sum();
        assert_eq!(steps, 1);
        wheel.reset();
        let steps: i32 = (0..4)
            .map(|_| wheel.lines(1.0, MouseWheelUnit::Line, 16.0, 24, plain))
            .sum();
        assert_eq!(steps, 13);
        wheel.reset();
        assert_eq!(
            wheel.lines(
                1.0,
                MouseWheelUnit::Line,
                16.0,
                24,
                Modifiers { alt: true, ..plain }
            ),
            16
        );
        wheel.reset();
        assert_eq!(
            wheel.lines(f32::NAN, MouseWheelUnit::Point, 16.0, 24, plain),
            0
        );
    }

    #[test]
    fn wheel_accumulates_trackpad_motion_and_ignores_shift() {
        use eframe::egui::MouseWheelUnit;
        let mut wheel = WheelTracker::default();
        let plain = Modifiers::default();
        assert!(!wheel.consume(5.0, MouseWheelUnit::Point, 15.0, 24, plain));
        assert!(!wheel.consume(5.0, MouseWheelUnit::Point, 15.0, 24, plain));
        assert!(wheel.consume(40.0, MouseWheelUnit::Point, 15.0, 24, plain));
        assert!(wheel.consume(-1.0, MouseWheelUnit::Line, 15.0, 24, plain));
        assert!(!wheel.consume(
            1.0,
            MouseWheelUnit::Line,
            15.0,
            24,
            Modifiers {
                shift: true,
                ..plain
            }
        ));
    }
}
