//! Observe OSC 52 and tmux DCS passthrough without rewriting the terminal stream.
//!
//! tmux doubles escape bytes inside its DCS envelope. Keep state across reads so
//! a split UTF-8/base64 payload or a split ST terminator is handled correctly.
use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine as _};

const MAX_CONTROL_STRING: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Osc,
    Dcs,
    Other,
}

#[derive(Default)]
enum State {
    #[default]
    Ground,
    Escape,
    String {
        kind: Kind,
        bytes: Vec<u8>,
        esc: bool,
        overflow: bool,
    },
}

#[derive(Default)]
pub struct Osc52Observer {
    state: State,
}

impl Osc52Observer {
    /// Returns clipboard writes ending at byte offsets within `input`.
    pub fn advance(&mut self, input: &[u8]) -> Vec<(usize, String)> {
        let mut writes = Vec::new();
        for (index, &b) in input.iter().enumerate() {
            let state = std::mem::take(&mut self.state);
            self.state = match state {
                State::Ground if b == 0x1b => State::Escape,
                State::Ground => State::Ground,
                State::Escape => match b {
                    b']' => string(Kind::Osc),
                    b'P' => string(Kind::Dcs),
                    b'_' | b'^' | b'X' => string(Kind::Other),
                    0x1b => State::Escape,
                    _ => State::Ground,
                },
                State::String {
                    kind,
                    mut bytes,
                    mut esc,
                    mut overflow,
                } => {
                    if (esc && b == b'\\') || (kind == Kind::Osc && !esc && b == 7) {
                        if !overflow {
                            let texts = match kind {
                                Kind::Osc => osc52(&bytes).into_iter().collect(),
                                Kind::Dcs => tmux_osc52(&bytes),
                                Kind::Other => Vec::new(),
                            };
                            writes.extend(texts.into_iter().map(|text| (index + 1, text)));
                        }
                        State::Ground
                    } else if b == 0x18 || b == 0x1a {
                        // CAN and SUB cancel control strings.
                        State::Ground
                    } else {
                        if esc {
                            push(&mut bytes, 0x1b, &mut overflow);
                            esc = false;
                            // In tmux's DCS, ESC ESC is a literal escaped ESC;
                            // the second ESC must not start the outer ST.
                            if kind == Kind::Dcs && b == 0x1b {
                                push(&mut bytes, b, &mut overflow);
                            } else if b == 0x1b {
                                esc = true;
                            } else {
                                push(&mut bytes, b, &mut overflow);
                            }
                        } else if b == 0x1b {
                            esc = true;
                        } else {
                            push(&mut bytes, b, &mut overflow);
                        }
                        State::String {
                            kind,
                            bytes,
                            esc,
                            overflow,
                        }
                    }
                }
            };
        }
        writes
    }
}

fn string(kind: Kind) -> State {
    State::String {
        kind,
        bytes: Vec::new(),
        esc: false,
        overflow: false,
    }
}

fn push(bytes: &mut Vec<u8>, b: u8, overflow: &mut bool) {
    if bytes.len() < MAX_CONTROL_STRING && !*overflow {
        bytes.push(b);
    } else {
        *overflow = true;
    }
}

fn osc52(bytes: &[u8]) -> Option<String> {
    let rest = bytes.strip_prefix(b"52;")?;
    let split = rest.iter().position(|&b| b == b';')?;
    let (target, payload) = (&rest[..split], &rest[split + 1..]);
    if (!target.is_empty() && !target.contains(&b'c')) || payload.is_empty() || payload == b"?" {
        return None;
    }
    // Browser atob permits omitted padding and ASCII whitespace.
    let mut normalized: Vec<u8> = payload
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let padded_len = normalized.len();
    let padding = normalized.iter().rev().take_while(|&&b| b == b'=').count();
    if padding > 2 || (padding > 0 && padded_len % 4 != 0) {
        return None;
    }
    while normalized.last() == Some(&b'=') {
        normalized.pop();
    }
    let expected_padding = (4 - normalized.len() % 4) % 4;
    if padding > 0 && padding != expected_padding {
        return None;
    }
    let decoded = STANDARD_NO_PAD.decode(normalized).ok()?;
    let text = String::from_utf8_lossy(&decoded).into_owned();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn tmux_osc52(bytes: &[u8]) -> Vec<String> {
    let Some(bytes) = bytes.strip_prefix(b"tmux;") else {
        return Vec::new();
    };
    let mut unescaped = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        unescaped.push(bytes[i]);
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&0x1b) {
            i += 1;
        }
        i += 1;
    }
    let mut result = Vec::new();
    let mut start = 0;
    while start + 5 <= unescaped.len() {
        let Some(offset) = unescaped[start..].windows(5).position(|w| w == b"\x1b]52;") else {
            break;
        };
        let begin = start + offset + 2;
        let mut end = begin;
        while end < unescaped.len()
            && unescaped[end] != 7
            && !(unescaped[end] == 0x1b && unescaped.get(end + 1) == Some(&b'\\'))
        {
            end += 1;
        }
        if end == unescaped.len() {
            break;
        }
        if let Some(text) = osc52(&unescaped[begin..end]) {
            result.push(text);
        }
        start = end + if unescaped[end] == 7 { 1 } else { 2 };
    }
    result
}
