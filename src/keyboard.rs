//! Xterm-compatible keyboard and paste encoding.
use alacritty_terminal::term::TermMode;
use eframe::egui::{ImeEvent, Key, Modifiers};

#[derive(Default, Debug)]
pub struct ImeState {
    pub active: bool,
    pub preedit: String,
}
impl ImeState {
    pub fn clear(&mut self) {
        self.active = false;
        self.preedit.clear();
    }
    /// Only committed text is sent to the terminal; preedit remains local.
    pub fn event(&mut self, event: ImeEvent) -> Option<Vec<u8>> {
        match event {
            ImeEvent::Enabled => {
                // On macOS this can mean the input method is enabled, before
                // a composition starts; ordinary ASCII must still pass through.
                None
            }
            ImeEvent::Preedit(text) => {
                self.active = true;
                self.preedit = text;
                None
            }
            ImeEvent::Commit(text) => {
                self.clear();
                if text.is_empty() || text == "\n" || text == "\r" {
                    None
                } else {
                    Some(text.into_bytes())
                }
            }
            ImeEvent::Disabled => {
                self.clear();
                None
            }
        }
    }
    pub fn consumes_key(&self, key: Key, repeat: bool, committed_in_frame: bool) -> bool {
        let composition_key = matches!(
            key,
            Key::Backspace
                | Key::Delete
                | Key::ArrowUp
                | Key::ArrowDown
                | Key::ArrowLeft
                | Key::ArrowRight
                | Key::Enter
                | Key::Escape
                | Key::Tab
                | Key::PageUp
                | Key::PageDown
                | Key::Home
                | Key::End
        );
        (self.active && (composition_key || repeat)) || (committed_in_frame && key == Key::Enter)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Zoom {
    size: u16,
    base: u16,
}
impl Zoom {
    pub fn new(base: u16) -> Self {
        Self { size: base, base }
    }
    pub fn sync(&mut self, base: u16) {
        if self.base != base {
            self.base = base;
            self.size = base;
        }
    }
    pub fn size(&self) -> u16 {
        self.size
    }
    pub fn change(&mut self, delta: i16) {
        self.size = (i32::from(self.size) + i32::from(delta)).clamp(8, 40) as u16;
    }
}

pub fn zoom_shortcut(key: Key, m: Modifiers) -> Option<i16> {
    if !m.ctrl && !m.mac_cmd {
        return None;
    }
    match key {
        Key::Plus | Key::Equals => Some(1),
        // Shift+Ctrl+- produces Ctrl+_ in xterm, rather than zooming out.
        Key::Minus if !m.shift => Some(-1),
        _ => None,
    }
}

/// Printable input is delivered separately by egui as text/IME events.
pub fn key_bytes(key: Key, m: Modifiers, mode: TermMode) -> Option<Vec<u8>> {
    // Ctrl/Cmd+V is reserved for the native paste event, as in the reference.
    if key == Key::V && (m.ctrl || m.mac_cmd) && !m.alt && !m.shift {
        return None;
    }
    let modifier = 1
        + u8::from(m.shift)
        + 2 * u8::from(m.alt)
        + 4 * u8::from(m.ctrl)
        + 8 * u8::from(m.mac_cmd);
    let app = mode.contains(TermMode::APP_CURSOR);
    // These keys have dedicated xterm behavior even with Ctrl held.
    match key {
        Key::Backspace => {
            return Some(if m.alt {
                vec![0x1b, if m.ctrl { 8 } else { 127 }]
            } else {
                vec![if m.ctrl { 8 } else { 127 }]
            })
        }
        Key::Enter => {
            return Some(if m.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            })
        }
        Key::Escape => {
            return Some(if m.alt {
                b"\x1b\x1b".to_vec()
            } else {
                b"\x1b".to_vec()
            })
        }
        Key::Tab => {
            return Some(if m.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            })
        }
        Key::Insert if m.shift || m.ctrl => return None,
        Key::Insert => return Some(b"\x1b[2~".to_vec()),
        Key::PageUp | Key::PageDown if m.shift => return None,
        Key::PageUp | Key::PageDown if !m.ctrl => {
            return Some(if key == Key::PageUp {
                b"\x1b[5~".to_vec()
            } else {
                b"\x1b[6~".to_vec()
            })
        }
        Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight if m.mac_cmd => {
            return None
        }
        _ => {}
    }
    let sequence = match key {
        Key::ArrowUp => Some(("A", 0)),
        Key::ArrowDown => Some(("B", 0)),
        Key::ArrowRight => Some(("C", 0)),
        Key::ArrowLeft => Some(("D", 0)),
        Key::Home => Some(("H", 0)),
        Key::End => Some(("F", 0)),
        Key::Delete => Some(("3", 1)),
        Key::PageUp => Some(("5", 1)),
        Key::PageDown => Some(("6", 1)),
        Key::F1 => Some(("P", 2)),
        Key::F2 => Some(("Q", 2)),
        Key::F3 => Some(("R", 2)),
        Key::F4 => Some(("S", 2)),
        Key::F5 => Some(("15", 1)),
        Key::F6 => Some(("17", 1)),
        Key::F7 => Some(("18", 1)),
        Key::F8 => Some(("19", 1)),
        Key::F9 => Some(("20", 1)),
        Key::F10 => Some(("21", 1)),
        Key::F11 => Some(("23", 1)),
        Key::F12 => Some(("24", 1)),
        _ => None,
    };
    if let Some((suffix, kind)) = sequence {
        return Some(
            if kind == 1 {
                if modifier == 1 {
                    format!("\x1b[{suffix}~")
                } else {
                    format!("\x1b[{suffix};{modifier}~")
                }
            } else if modifier != 1 {
                format!("\x1b[1;{modifier}{suffix}")
            } else if kind == 2 || app {
                format!("\x1bO{suffix}")
            } else {
                format!("\x1b[{suffix}")
            }
            .into_bytes(),
        );
    }
    // In xterm's Alt/meta path, digits and punctuation use their printable
    // shifted or unshifted form even when Ctrl is also pressed.
    if m.ctrl && m.alt && !m.mac_cmd {
        let pair = match key {
            Key::Num0 => Some(('0', ')')),
            Key::Num1 | Key::Exclamationmark => Some(('1', '!')),
            Key::Num2 => Some(('2', '@')),
            Key::Num3 => Some(('3', '#')),
            Key::Num4 => Some(('4', '$')),
            Key::Num5 => Some(('5', '%')),
            Key::Num6 => Some(('6', '^')),
            Key::Num7 => Some(('7', '&')),
            Key::Num8 => Some(('8', '*')),
            Key::Num9 => Some(('9', '(')),
            Key::Semicolon | Key::Colon => Some((';', ':')),
            Key::Equals | Key::Plus => Some(('=', '+')),
            Key::Comma => Some((',', '<')),
            Key::Minus => Some(('-', '_')),
            Key::Period => Some(('.', '>')),
            Key::Slash | Key::Questionmark => Some(('/', '?')),
            Key::Backtick => Some(('`', '~')),
            Key::OpenBracket | Key::OpenCurlyBracket => Some(('[', '{')),
            Key::Backslash | Key::Pipe => Some(('\\', '|')),
            Key::CloseBracket | Key::CloseCurlyBracket => Some((']', '}')),
            Key::Quote => Some(('\'', '"')),
            _ => None,
        };
        if let Some((normal, shifted)) = pair {
            return Some(vec![0x1b, if m.shift { shifted } else { normal } as u8]);
        }
    }
    if m.ctrl && m.shift && !m.alt && !m.mac_cmd {
        match key {
            Key::Num2 => return Some(vec![0]),
            Key::Minus => return Some(vec![31]),
            _ => (),
        }
    }
    if m.ctrl && !m.mac_cmd && (!m.shift || m.alt) {
        let byte = match key {
            Key::A => 1,
            Key::B => 2,
            Key::C => 3,
            Key::D => 4,
            Key::E => 5,
            Key::F => 6,
            Key::G => 7,
            Key::H => 8,
            Key::I => 9,
            Key::J => 10,
            Key::K => 11,
            Key::L => 12,
            Key::M => 13,
            Key::N => 14,
            Key::O => 15,
            Key::P => 16,
            Key::Q => 17,
            Key::R => 18,
            Key::S => 19,
            Key::T => 20,
            Key::U => 21,
            Key::V => 22,
            Key::W => 23,
            Key::X => 24,
            Key::Y => 25,
            Key::Z => 26,
            Key::Space => 0,
            Key::OpenBracket | Key::Num3 => 27,
            Key::Backslash | Key::Num4 => 28,
            Key::CloseBracket | Key::Num5 => 29,
            Key::Num6 => 30,
            Key::Num7 => 31,
            Key::Num8 => 127,
            _ => return None,
        };
        return Some(if m.alt { vec![0x1b, byte] } else { vec![byte] });
    }
    None
}

pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    if mode.contains(TermMode::BRACKETED_PASTE) {
        format!("\x1b[200~{normalized}\x1b[201~").into_bytes()
    } else {
        normalized.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ime_commits_once_and_does_not_send_candidates_or_navigation() {
        let mut ime = ImeState::default();
        assert!(ime.event(ImeEvent::Enabled).is_none());
        assert!(!ime.active);
        assert!(ime.event(ImeEvent::Preedit("にほ".into())).is_none());
        assert!(ime.consumes_key(Key::ArrowDown, false, false));
        assert!(ime.consumes_key(Key::Enter, false, false));
        assert_eq!(
            ime.event(ImeEvent::Commit("日本".into())).unwrap(),
            "日本".as_bytes()
        );
        assert!(!ime.active && ime.preedit.is_empty());
        assert!(ime.consumes_key(Key::Enter, false, true));
        assert!(!ime.consumes_key(Key::Enter, false, false));
        assert!(ime.event(ImeEvent::Disabled).is_none());
        assert!(ime.event(ImeEvent::Commit("\n".into())).is_none());
    }
    #[test]
    fn zoom_is_per_terminal_bounded_and_tracks_changed_setting() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(zoom_shortcut(Key::Equals, ctrl), Some(1));
        assert_eq!(zoom_shortcut(Key::Minus, ctrl), Some(-1));
        assert_eq!(zoom_shortcut(Key::Equals, Modifiers::default()), None);
        let mut first = Zoom::new(14);
        let second = Zoom::new(14);
        first.change(100);
        assert_eq!(first.size(), 40);
        assert_eq!(second.size(), 14);
        first.sync(14);
        assert_eq!(first.size(), 40);
        first.sync(16);
        assert_eq!(first.size(), 16);
        first.change(-100);
        assert_eq!(first.size(), 8);
    }
    #[test]
    fn terminal_shortcuts_and_modified_navigation() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let shift_ctrl = Modifiers {
            shift: true,
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(key_bytes(Key::B, ctrl, TermMode::NONE).unwrap(), b"\x02");
        assert!(key_bytes(Key::C, shift_ctrl, TermMode::NONE).is_none());
        assert!(key_bytes(Key::V, ctrl, TermMode::NONE).is_none());
        assert_eq!(
            key_bytes(Key::ArrowLeft, ctrl, TermMode::APP_CURSOR).unwrap(),
            b"\x1b[1;5D"
        );
        assert!(key_bytes(Key::PageUp, shift_ctrl, TermMode::NONE).is_none());
        assert_eq!(
            key_bytes(Key::F5, Modifiers::default(), TermMode::NONE).unwrap(),
            b"\x1b[15~"
        );
        assert_eq!(
            key_bytes(Key::ArrowUp, Modifiers::default(), TermMode::APP_CURSOR).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            key_bytes(
                Key::Tab,
                Modifiers {
                    shift: true,
                    ..Default::default()
                },
                TermMode::NONE
            )
            .unwrap(),
            b"\x1b[Z"
        );
    }
    #[test]
    fn reference_modified_control_and_navigation_keys() {
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let alt = Modifiers {
            alt: true,
            ..Default::default()
        };
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let shift_alt = Modifiers {
            shift: true,
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            key_bytes(Key::Backspace, ctrl, TermMode::NONE).unwrap(),
            b"\x08"
        );
        assert_eq!(
            key_bytes(Key::Backspace, ctrl_alt, TermMode::NONE).unwrap(),
            b"\x1b\x08"
        );
        assert_eq!(key_bytes(Key::Enter, ctrl, TermMode::NONE).unwrap(), b"\r");
        assert_eq!(
            key_bytes(Key::Enter, ctrl_alt, TermMode::NONE).unwrap(),
            b"\x1b\r"
        );
        assert_eq!(key_bytes(Key::Tab, alt, TermMode::NONE).unwrap(), b"\t");
        assert_eq!(
            key_bytes(Key::Tab, shift_alt, TermMode::NONE).unwrap(),
            b"\x1b[Z"
        );
        assert!(key_bytes(Key::Insert, ctrl, TermMode::NONE).is_none());
        assert_eq!(
            key_bytes(Key::Insert, alt, TermMode::NONE).unwrap(),
            b"\x1b[2~"
        );
        assert_eq!(
            key_bytes(Key::PageUp, alt, TermMode::NONE).unwrap(),
            b"\x1b[5~"
        );
        assert_eq!(
            key_bytes(Key::PageDown, ctrl, TermMode::NONE).unwrap(),
            b"\x1b[6;5~"
        );
    }
    #[test]
    fn reference_control_alt_punctuation_and_shifted_control_characters() {
        let ctrl_alt = Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let ctrl_alt_shift = Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_shift = Modifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        assert_eq!(
            key_bytes(Key::Num3, ctrl_alt, TermMode::NONE).unwrap(),
            b"\x1b3"
        );
        assert_eq!(
            key_bytes(Key::Num3, ctrl_alt_shift, TermMode::NONE).unwrap(),
            b"\x1b#"
        );
        assert_eq!(
            key_bytes(Key::OpenBracket, ctrl_alt, TermMode::NONE).unwrap(),
            b"\x1b["
        );
        assert_eq!(
            key_bytes(Key::V, ctrl_alt, TermMode::NONE).unwrap(),
            b"\x1b\x16"
        );
        assert_eq!(
            key_bytes(Key::Num2, ctrl_shift, TermMode::NONE).unwrap(),
            b"\0"
        );
        assert!(key_bytes(
            Key::Num2,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
            TermMode::NONE
        )
        .is_none());
        assert_eq!(
            key_bytes(Key::Minus, ctrl_shift, TermMode::NONE).unwrap(),
            b"\x1f"
        );
        assert_eq!(zoom_shortcut(Key::Minus, ctrl_shift), None);
    }
    #[test]
    fn paste_normalizes_line_endings_and_brackets_once() {
        assert_eq!(
            paste_bytes("a\r\nb\nc", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a\rb\rc\x1b[201~"
        );
        assert_eq!(paste_bytes("a\nb", TermMode::NONE), b"a\rb");
    }
}
