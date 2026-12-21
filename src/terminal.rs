//! Terminal state independent of the window and transport.
use std::sync::mpsc::{self, Receiver, Sender};

use crate::osc52::Osc52Observer;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Row};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{
    cell::{Cell, Flags, Hyperlink},
    ClipboardType, Config, Osc52, Term,
};
use alacritty_terminal::vte::ansi::Processor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Size {
    pub fn new(cols: u16, rows: u16) -> Self {
        // Alacritty requires at least two columns and one row.
        Self {
            cols: cols.max(2),
            rows: rows.max(1),
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

#[derive(Clone)]
pub struct EventSink(Sender<Event>);

impl EventListener for EventSink {
    fn send_event(&self, event: Event) {
        // Match the identity reported by the pinned xterm.js frontend.
        let event = match event {
            Event::PtyWrite(text) if text == "\x1b[?6c" => Event::PtyWrite("\x1b[?1;2c".into()),
            Event::PtyWrite(text) if text == "\x1b[>0;2600;1c" => {
                Event::PtyWrite("\x1b[>0;276;0c".into())
            }
            event => event,
        };
        let _ = self.0.send(event);
    }
}

pub struct Terminal {
    pub term: Term<EventSink>,
    parser: Processor,
    events: Receiver<Event>,
    event_sink: EventSink,
    osc52: Osc52Observer,
    utf8_pending: Vec<u8>,
    size: Size,
    requested_history: usize,
    word_anchor: Option<(Point, Point)>,
}

/// A contiguous OSC 8 link within the visible viewport, in row-major cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleLink {
    pub hyperlink: Hyperlink,
    pub start: usize,
    pub end: usize,
}

// Even a blank history line has a Cell for every column. Budget the fixed
// grid storage separately from visible rows and optional per-cell data.
fn history_limit(size: Size, requested: usize) -> usize {
    const HISTORY_BYTES: usize = 64 * 1024 * 1024;
    let row_bytes = size_of::<Row<Cell>>() + usize::from(size.cols) * size_of::<Cell>();
    requested.min(HISTORY_BYTES / row_bytes)
}

impl Terminal {
    pub fn new(size: Size) -> Self {
        Self::with_history(size, 50_000)
    }

    pub fn with_history(size: Size, history: usize) -> Self {
        let (tx, rx) = mpsc::channel();
        let config = Config {
            scrolling_history: history_limit(size, history),
            osc52: Osc52::Disabled,
            default_cursor_style: alacritty_terminal::vte::ansi::CursorStyle {
                shape: alacritty_terminal::vte::ansi::CursorShape::Block,
                blinking: true,
            },
            ..Config::default()
        };
        let event_sink = EventSink(tx);
        Self {
            term: Term::new(config, &size, event_sink.clone()),
            parser: Processor::new(),
            events: rx,
            event_sink,
            osc52: Osc52Observer::default(),
            utf8_pending: Vec::new(),
            size,
            requested_history: history,
            word_anchor: None,
        }
    }

    pub fn advance(&mut self, bytes: &[u8]) {
        // xterm.js decodes a byte stream before parsing: malformed UTF-8 and
        // BOMs are discarded, and incomplete codepoints wait for the next read.
        // Keeping parser calls on UTF-8 boundaries also avoids vte 0.15's
        // partial-codepoint bug, which can skip following valid text.
        if self.utf8_pending.is_empty()
            && (bytes.is_ascii()
                || (std::str::from_utf8(bytes).is_ok() && !needs_normalization(bytes)))
        {
            self.advance_decoded(bytes);
            return;
        }
        let mut combined;
        let mut rest = if self.utf8_pending.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.utf8_pending);
            combined.extend_from_slice(bytes);
            &combined
        };
        let mut valid = Vec::with_capacity(rest.len());
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    append_normalized(&mut valid, text);
                    break;
                }
                Err(error) => {
                    let split = error.valid_up_to();
                    append_normalized(
                        &mut valid,
                        std::str::from_utf8(&rest[..split]).expect("valid UTF-8 prefix"),
                    );
                    rest = &rest[split..];
                    if let Some(invalid) = error.error_len() {
                        rest = &rest[invalid..];
                    } else {
                        self.utf8_pending.extend_from_slice(rest);
                        break;
                    }
                }
            }
        }
        self.advance_decoded(&valid);
    }

    fn advance_decoded(&mut self, bytes: &[u8]) {
        let old_range = self
            .word_anchor
            .and_then(|_| self.term.selection.as_ref()?.to_range(&self.term));
        let mut start = 0;
        for (end, text) in self.osc52.advance(bytes) {
            self.parser.advance(&mut self.term, &bytes[start..end]);
            self.event_sink
                .send_event(Event::ClipboardStore(ClipboardType::Clipboard, text));
            start = end;
        }
        self.parser.advance(&mut self.term, &bytes[start..]);
        if let Some(anchor) = &mut self.word_anchor {
            let new_range = self
                .term
                .selection
                .as_ref()
                .and_then(|selection| selection.to_range(&self.term));
            match (old_range, new_range) {
                (Some(old), Some(new))
                    if old.start.column == new.start.column
                        && old.end.column == new.end.column
                        && new.start.line.0 - old.start.line.0
                            == new.end.line.0 - old.end.line.0 =>
                {
                    let shift = new.start.line.0 - old.start.line.0;
                    anchor.0.line.0 += shift;
                    anchor.1.line.0 += shift;
                }
                _ => self.word_anchor = None,
            }
        }
    }

    pub fn resize(&mut self, size: Size) {
        if self.size != size {
            // Reflow may move individual words across rows; avoid a stale drag anchor.
            self.word_anchor = None;
            if self.size.cols != size.cols {
                // Evict old rows before widening can allocate a larger buffer for each.
                self.term
                    .set_scrolling_history(history_limit(size, self.requested_history));
            }
            self.term.resize(size);
            self.size = size;
        }
    }

    pub fn take_events(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.events.try_iter()
    }

    /// Positions are zero-based screen coordinates; account for scrollback.
    pub fn begin_selection(&mut self, col: usize, row: usize, side: Side) {
        self.word_anchor = None;
        let point = self.selection_point(col, row);
        self.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
    }

    pub fn begin_block_selection(&mut self, col: usize, row: usize, side: Side) {
        self.word_anchor = None;
        let point = self.selection_point(col, row);
        self.term.selection = Some(Selection::new(SelectionType::Block, point, side));
    }

    pub fn begin_line_selection(&mut self, col: usize, row: usize) {
        self.word_anchor = None;
        let point = self.selection_point(col, row);
        self.term.selection = Some(Selection::new(SelectionType::Lines, point, Side::Left));
    }

    pub fn begin_word_selection(&mut self, col: usize, row: usize) {
        let point = self.selection_point(col, row);
        let range = if let Some(link) = self.visible_link_at(col, row) {
            let cols = self.size.cols as usize;
            (
                self.selection_point(link.start % cols, link.start / cols),
                self.selection_point(link.end % cols, link.end / cols),
            )
        } else {
            self.word_range(point)
        };
        self.word_anchor = Some(range);
        self.set_word_selection(range.0, range.1);
    }

    fn set_word_selection(&mut self, start: Point, end: Point) {
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        self.term.selection = Some(selection);
    }

    fn word_range(&self, point: Point) -> (Point, Point) {
        let grid = self.term.grid();
        let last_col = self.size.cols as usize - 1;
        let mut start = point;
        let mut end = point;
        let space = grid[point.line][point.column].c == ' '
            && !grid[point.line][point.column]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER);
        let matches = |p: Point| {
            let cell = &grid[p.line][p.column];
            if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                return !space;
            }
            if space {
                cell.c == ' '
            } else {
                !" ()[]{}',\"`".contains(cell.c)
            }
        };
        loop {
            let previous = if start.column.0 > 0 {
                Point::new(start.line, Column(start.column.0 - 1))
            } else if !space
                && start.line.0 > -(grid.history_size() as i32)
                && grid[Line(start.line.0 - 1)][Column(last_col)]
                    .flags
                    .contains(Flags::WRAPLINE)
            {
                Point::new(Line(start.line.0 - 1), Column(last_col))
            } else {
                break;
            };
            if !matches(previous) {
                break;
            }
            start = previous;
        }
        loop {
            let next = if end.column.0 < last_col {
                Point::new(end.line, Column(end.column.0 + 1))
            } else if !space
                && end.line.0 < self.size.rows as i32 - 1
                && grid[end.line][end.column].flags.contains(Flags::WRAPLINE)
            {
                Point::new(Line(end.line.0 + 1), Column(0))
            } else {
                break;
            };
            if !matches(next) {
                break;
            }
            end = next;
        }
        (start, end)
    }

    pub fn update_selection(&mut self, col: usize, row: usize, side: Side) {
        let point = self.selection_point(col, row);
        if let Some(anchor) = self.word_anchor {
            let key = |p: Point| (p.line.0, p.column.0);
            let range = if key(point) >= key(anchor.0) && key(point) <= key(anchor.1) {
                anchor
            } else {
                self.word_range(point)
            };
            let start = if key(range.0) < key(anchor.0) {
                range.0
            } else {
                anchor.0
            };
            let end = if key(range.1) > key(anchor.1) {
                range.1
            } else {
                anchor.1
            };
            self.set_word_selection(start, end);
        } else if let Some(selection) = &mut self.term.selection {
            selection.update(point, side);
        }
    }

    pub fn is_block_selection(&self) -> bool {
        self.term
            .selection
            .as_ref()
            .is_some_and(|selection| selection.ty == SelectionType::Block)
    }

    pub fn selection_text(&self) -> Option<String> {
        let mut text = self.term.selection_to_string()?;
        if matches!(
            self.term.selection.as_ref().map(|selection| selection.ty),
            Some(SelectionType::Lines)
        ) {
            text.pop(); // Alacritty adds a newline that xterm's line selection omits.
        }
        text = text.replace('\u{a0}', " ");
        if cfg!(windows) {
            text = text.replace('\n', "\r\n");
        }
        Some(text)
    }

    pub fn clear_selection(&mut self) {
        self.word_anchor = None;
        self.term.selection = None;
    }

    pub fn visible_link_at(&self, col: usize, row: usize) -> Option<VisibleLink> {
        let cols = self.size.cols as usize;
        let rows = self.size.rows as usize;
        if col >= cols || row >= rows {
            return None;
        }
        let grid = self.term.grid();
        let offset = grid.display_offset() as i32;
        let cell = |index: usize| &grid[Line((index / cols) as i32 - offset)][Column(index % cols)];
        let index = row * cols + col;
        let hyperlink = cell(index).hyperlink()?;
        let same_link = |index: usize| cell(index).hyperlink().as_ref() == Some(&hyperlink);
        let mut start = index;
        while start > 0
            && (!start.is_multiple_of(cols) || cell(start - 1).flags.contains(Flags::WRAPLINE))
            && same_link(start - 1)
        {
            start -= 1;
        }
        let mut end = index;
        while end + 1 < rows * cols
            && (!(end + 1).is_multiple_of(cols) || cell(end).flags.contains(Flags::WRAPLINE))
            && same_link(end + 1)
        {
            end += 1;
        }
        Some(VisibleLink {
            hyperlink,
            start,
            end,
        })
    }

    fn selection_point(&self, col: usize, row: usize) -> Point {
        let col = col.min(self.size.cols as usize - 1);
        let row = row.min(self.size.rows as usize - 1) as i32;
        Point::new(
            Line(row - self.term.grid().display_offset() as i32),
            Column(col),
        )
    }
}

fn needs_normalization(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|window| window == [0xef, 0xbb, 0xbf])
        || bytes
            .windows(2)
            .any(|window| window[0] == 0xc2 && matches!(window[1], 0x90 | 0x98 | 0x9b..=0x9f))
}

fn append_normalized(target: &mut Vec<u8>, value: &str) {
    let mut start = 0;
    for (index, character) in value.char_indices() {
        let replacement: Option<&[u8]> = match character {
            '\u{feff}' => Some(b""),
            '\u{90}' => Some(b"\x1bP"),
            '\u{98}' => Some(b"\x1bX"),
            '\u{9b}' => Some(b"\x1b["),
            '\u{9c}' => Some(b"\x1b\\"),
            '\u{9d}' => Some(b"\x1b]"),
            '\u{9e}' => Some(b"\x1b^"),
            '\u{9f}' => Some(b"\x1b_"),
            _ => None,
        };
        if let Some(replacement) = replacement {
            target.extend_from_slice(&value.as_bytes()[start..index]);
            target.extend_from_slice(replacement);
            start = index + character.len_utf8();
        }
    }
    target.extend_from_slice(&value.as_bytes()[start..]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::{Column, Line};

    fn row(t: &Terminal, line: i32, width: usize) -> String {
        (0..width)
            .map(|i| t.term.grid()[Line(line)][Column(i)].c)
            .collect()
    }

    #[test]
    fn configured_history_limits_new_terminals() {
        let mut short = Terminal::with_history(Size::new(20, 2), 3);
        let mut long = Terminal::with_history(Size::new(20, 2), 10);
        for _ in 0..20 {
            short.advance(b"line\r\n");
            long.advance(b"line\r\n");
        }
        assert_eq!(short.term.grid().history_size(), 3);
        assert_eq!(long.term.grid().history_size(), 10);
    }

    #[test]
    fn scrollback_budget_tracks_width_even_on_the_alternate_screen() {
        let mut t = Terminal::new(Size::new(80, 4));
        let batch = b"line\r\n".repeat(500);
        for _ in 0..12 {
            t.advance(&batch);
        }
        assert_eq!(t.term.grid().history_size(), 5997);
        t.advance(b"\x1b[?1049h");
        t.resize(Size::new(512, 4));
        t.advance(b"\x1b[?1049l");
        let limit = (64 * 1024 * 1024) / (512 * size_of::<Cell>());
        assert!(t.term.grid().history_size() <= limit);
        assert_eq!(row(&t, -1, 4), "line");
        t.advance(&batch);
        assert!(t.term.grid().history_size() <= limit);
        t.resize(Size::new(80, 4));
        t.advance(&batch);
        assert!(t.term.grid().history_size() > limit);
    }

    #[test]
    fn narrow_reflow_preserves_the_newest_rows_in_order() {
        let mut t = Terminal::with_history(Size::new(12, 2), 3);
        t.advance(b"aaaaaaaaaaaa\r\nabcdefghijkl\r\n");
        t.resize(Size::new(2, 2));
        assert_eq!(t.term.grid().history_size(), 3);
        assert_eq!(row(&t, -3, 2), "ef");
        assert_eq!(row(&t, -2, 2), "gh");
        assert_eq!(row(&t, -1, 2), "ij");
        assert_eq!(row(&t, 0, 2), "kl");
        assert_eq!(row(&t, 1, 2), "  ");
    }

    #[test]
    fn every_focus_mode_enable_requests_an_immediate_report() {
        let mut terminal = Terminal::new(Size::new(80, 24));
        for byte in b"\x1b[?1004h\x1b[?1004h\x1b[?1004l" {
            terminal.advance(std::slice::from_ref(byte));
        }
        assert_eq!(
            terminal
                .take_events()
                .filter(|event| matches!(event, Event::FocusReport))
                .count(),
            2
        );
        assert!(!terminal
            .term
            .mode()
            .contains(alacritty_terminal::term::TermMode::FOCUS_IN_OUT));
    }

    #[test]
    fn stream_chunking_preserves_utf8_and_escape_sequences() {
        let bytes = "hello \u{1b}[31m世界\u{1b}[0m!".as_bytes();
        let mut whole = Terminal::new(Size::new(30, 4));
        let mut split = Terminal::new(Size::new(30, 4));
        whole.advance(bytes);
        for byte in bytes {
            split.advance(std::slice::from_ref(byte));
        }
        assert_eq!(row(&whole, 0, 30), row(&split, 0, 30));
        assert_eq!(
            whole.term.grid()[Line(0)][Column(6)].fg,
            split.term.grid()[Line(0)][Column(6)].fg
        );
    }

    #[test]
    fn split_combining_character_does_not_consume_following_text() {
        let bytes = "A界e\u{301} Ω".as_bytes();
        let mut reference = Terminal::new(Size::new(30, 4));
        reference.advance(bytes);
        let expected = row(&reference, 0, 30);
        for first in 0..=bytes.len() {
            for second in first..=bytes.len() {
                let mut terminal = Terminal::new(Size::new(30, 4));
                terminal.advance(&bytes[..first]);
                terminal.advance(&bytes[first..second]);
                terminal.advance(&bytes[second..]);
                assert_eq!(
                    row(&terminal, 0, 30),
                    expected,
                    "split at {first}, {second}"
                );
                assert_eq!(
                    terminal.term.grid().cursor.point,
                    reference.term.grid().cursor.point
                );
            }
        }
    }

    #[test]
    fn malformed_utf8_and_device_identity_match_reference() {
        let mut t = Terminal::new(Size::new(20, 4));
        t.advance(b"a\xe2\x82");
        t.advance(b"\x1b[31mZ\xffq\xef\xbb\xbf\x1b[c\x1b[>c");
        assert!(row(&t, 0, 6).starts_with("aZq"));
        let responses: String = t
            .take_events()
            .filter_map(|event| match event {
                Event::PtyWrite(data) => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(responses, "\x1b[?1;2c\x1b[>0;276;0c");
    }

    #[test]
    fn decoder_runs_before_osc52_observation() {
        let mut terminal = Terminal::new(Size::new(20, 4));
        for part in [b"\x1b]52;c;aG".as_slice(), b"\xffk=\x07".as_slice()] {
            terminal.advance(part);
        }
        assert!(terminal
            .take_events()
            .any(|event| matches!(event, Event::ClipboardStore(_, ref text) if text == "hi")));
    }

    #[test]
    fn utf8_encoded_c1_sequences_reach_terminal_and_clipboard() {
        let mut terminal = Terminal::new(Size::new(20, 4));
        for byte in b"a\xc2\x9b31mZ\xc2\x9d52;c;aGk=\xc2\x9c" {
            terminal.advance(&[*byte]);
        }
        assert!(row(&terminal, 0, 4).starts_with("aZ"));
        assert_eq!(
            terminal.term.grid()[Line(0)][Column(1)].fg,
            alacritty_terminal::vte::ansi::Color::Named(
                alacritty_terminal::vte::ansi::NamedColor::Red
            )
        );
        assert!(terminal
            .take_events()
            .any(|event| matches!(event, Event::ClipboardStore(_, ref text) if text == "hi")));
    }

    #[test]
    fn unicode_width_follows_reference_default_for_emoji_and_cjk() {
        let mut terminal = Terminal::new(Size::new(20, 4));
        terminal.advance("A🐱界Z".as_bytes());
        let grid = terminal.term.grid();
        assert_eq!(grid.cursor.point.column.0, 5);
        assert_eq!(grid[Line(0)][Column(1)].c, '🐱');
        assert!(!grid[Line(0)][Column(1)]
            .flags
            .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR));
        assert!(grid[Line(0)][Column(2)]
            .flags
            .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR));
        assert_eq!(grid[Line(0)][Column(4)].c, 'Z');
    }

    #[test]
    fn alternate_screen_restores_primary_content() {
        let mut t = Terminal::new(Size::new(20, 4));
        t.advance(b"primary\x1b[?1049halternate\x1b[?1049l");
        assert!(row(&t, 0, 7).starts_with("primary"));
    }

    #[test]
    fn private_cursor_reports_and_1047_preserve_xterm_buffer_semantics() {
        let stream = b"before\x1b[?1047halt\x1b[?1047lafter\x1b[6n\x1b[?6n";
        for chunk_size in 1..=stream.len() {
            let mut terminal = Terminal::new(Size::new(12, 4));
            for chunk in stream.chunks(chunk_size) {
                terminal.advance(chunk);
            }
            assert_eq!(
                row(&terminal, 0, 12),
                "before   aft",
                "chunk size {chunk_size}"
            );
            assert!(
                row(&terminal, 1, 2).starts_with("er"),
                "chunk size {chunk_size}"
            );
            let output: String = terminal
                .take_events()
                .filter_map(|event| match event {
                    Event::PtyWrite(data) => Some(data),
                    _ => None,
                })
                .collect();
            assert_eq!(output, "\x1b[2;3R\x1b[?2;3R", "chunk size {chunk_size}");
        }
    }
    #[test]
    fn osc_colors_validate_component_width_and_round_like_xterm() {
        use alacritty_terminal::vte::ansi::Rgb;
        let mut terminal = Terminal::new(Size::new(80, 24));
        for byte in b"\x1b]4;1;rgb:009/000/fff\x07" {
            terminal.advance(&[*byte]);
        }
        assert_eq!(terminal.term.colors()[1], Some(Rgb { r: 1, g: 0, b: 255 }));
        terminal.advance(b"\x1b]4;1;rgb:1/22/333\x07");
        assert_eq!(terminal.term.colors()[1], Some(Rgb { r: 1, g: 0, b: 255 }));
        terminal.advance(b"\x1b]4;1;RGB:A/B/C\x07");
        assert_eq!(
            terminal.term.colors()[1],
            Some(Rgb {
                r: 170,
                g: 187,
                b: 204
            })
        );
        terminal.advance(b"\x1b]4;1;#1234\x07");
        assert_eq!(
            terminal.term.colors()[1],
            Some(Rgb {
                r: 170,
                g: 187,
                b: 204
            })
        );
    }

    #[test]
    fn cursor_style_honors_blinking_and_steady_requests() {
        use alacritty_terminal::vte::ansi::CursorShape;
        let mut terminal = Terminal::new(Size::new(80, 24));
        assert!(terminal.term.cursor_style().blinking);
        for (sequence, shape, blinking) in [
            (b"\x1b[1 q".as_slice(), CursorShape::Block, true),
            (b"\x1b[2 q".as_slice(), CursorShape::Block, false),
            (b"\x1b[3 q".as_slice(), CursorShape::Underline, true),
            (b"\x1b[4 q".as_slice(), CursorShape::Underline, false),
            (b"\x1b[5 q".as_slice(), CursorShape::Beam, true),
            (b"\x1b[6 q".as_slice(), CursorShape::Beam, false),
            (b"\x1b[0 q".as_slice(), CursorShape::Block, true),
        ] {
            terminal.advance(sequence);
            assert_eq!(terminal.term.cursor_style().shape, shape);
            assert_eq!(terminal.term.cursor_style().blinking, blinking);
        }
        terminal.advance(b"\x1b[?12l");
        assert!(!terminal.term.cursor_style().blinking);
        terminal.advance(b"\x1b[?12h");
        assert!(terminal.term.cursor_style().blinking);
    }

    #[test]
    fn soft_reset_preserves_screen_but_restores_modes_and_charset() {
        use alacritty_terminal::term::TermMode;
        let stream =
            b"\x1b[?1h\x1b[?2004h\x1b[4h\x1b[31m\x1b(0q\x1b[!pq\x1b[?1$p\x1b[?2004$p\x1b[4$p";
        for chunk_size in 1..=stream.len() {
            let mut terminal = Terminal::new(Size::new(12, 4));
            for chunk in stream.chunks(chunk_size) {
                terminal.advance(chunk);
            }
            assert_eq!(row(&terminal, 0, 2), "─q", "chunk size {chunk_size}");
            let mode = *terminal.term.mode();
            assert!(!mode
                .intersects(TermMode::APP_CURSOR | TermMode::BRACKETED_PASTE | TermMode::INSERT));
            let output: String = terminal
                .take_events()
                .filter_map(|event| match event {
                    Event::PtyWrite(data) => Some(data),
                    _ => None,
                })
                .collect();
            assert_eq!(output, "\x1b[?1;2$y\x1b[?2004;2$y\x1b[4;2$y");
        }
    }

    #[test]
    fn horizontal_tab_moves_without_writing_text_or_wrapping_early() {
        let mut terminal = Terminal::new(Size::new(12, 4));
        terminal.advance(b"a\tb");
        assert_eq!(row(&terminal, 0, 9), "a       b");
        let mut terminal = Terminal::new(Size::new(12, 4));
        terminal.advance(b"abcdefghijkl\tZ");
        assert_eq!(row(&terminal, 0, 12), "abcdefghijkl");
        assert_eq!(row(&terminal, 1, 1), "Z");
    }

    #[test]
    fn osc52_copy_survives_split_input() {
        let mut t = Terminal::new(Size::new(20, 4));
        for b in b"\x1b]52;c;aGVsbG8=\x07" {
            t.advance(&[*b]);
        }
        assert!(t
            .take_events()
            .any(|e| matches!(e, Event::ClipboardStore(_, ref s) if s == "hello")));
    }

    fn clipboard_events(t: &mut Terminal) -> Vec<String> {
        t.take_events()
            .filter_map(|event| match event {
                Event::ClipboardStore(ClipboardType::Clipboard, text) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn osc52_targets_and_terminators_match_reference() {
        let mut t = Terminal::new(Size::new(20, 4));
        t.advance(b"\x1b]52;;b25l\x07\x1b]52;pc;dHdv\x1b\\\x1b]52;p;bm8=\x07\x1b]52;c;?\x07\x1b]52;c;\x07");
        assert_eq!(clipboard_events(&mut t), ["one", "two"]);
    }

    #[test]
    fn osc52_rejects_excessive_base64_padding_directly_and_through_tmux() {
        let mut t = Terminal::new(Size::new(20, 4));
        t.advance(b"\x1b]52;c;aGVsbG8====\x07\x1bPtmux;\x1b\x1b]52;c;aGVsbG8====\x07\x1b\\");
        assert!(clipboard_events(&mut t).is_empty());
    }

    #[test]
    fn tmux_passthrough_works_at_every_chunk_boundary() {
        let stream = b"a\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\x1b]52;;d29ybGQ=\x1b\x1b\\\x1b\\b";
        for chunk in 1..=stream.len() {
            let mut t = Terminal::new(Size::new(20, 4));
            for bytes in stream.chunks(chunk) {
                t.advance(bytes);
            }
            assert_eq!(
                clipboard_events(&mut t),
                ["hello", "world"],
                "chunk size {chunk}"
            );
            assert!(row(&t, 0, 2).starts_with("ab"), "chunk size {chunk}");
        }
    }

    #[test]
    fn unrelated_control_strings_do_not_copy() {
        let mut t = Terminal::new(Size::new(20, 4));
        t.advance(b"\x1bPother;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\\x1b]0;\x1b]52;c;aGVsbG8=\x07");
        assert!(clipboard_events(&mut t).is_empty());
    }

    #[test]
    fn drag_selection_extracts_text_and_respects_scrollback() {
        let mut t = Terminal::new(Size::new(20, 2));
        t.advance(b"hello world\r\nline 2\r\nline 3");
        t.term
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(1));
        t.begin_selection(0, 0, Side::Left);
        t.update_selection(4, 0, Side::Right);
        assert_eq!(t.selection_text().as_deref(), Some("hello"));
        t.clear_selection();
        assert_eq!(t.selection_text(), None);
    }

    #[test]
    fn word_selection_matches_xterm_boundaries_and_dragging() {
        let mut t = Terminal::new(Size::new(40, 3));
        t.advance(b"alpha:beta foo/bar,baz   end");
        t.begin_word_selection(2, 0);
        assert_eq!(t.selection_text().as_deref(), Some("alpha:beta"));
        t.update_selection(16, 0, Side::Right);
        assert_eq!(t.selection_text().as_deref(), Some("alpha:beta foo/bar"));
        t.begin_word_selection(20, 0);
        assert_eq!(t.selection_text().as_deref(), Some("baz"));
        t.begin_word_selection(24, 0);
        assert_eq!(t.selection_text().as_deref(), Some("   "));
    }

    #[test]
    fn word_and_line_selection_follow_wrapped_and_wide_cells() {
        let mut t = Terminal::new(Size::new(6, 3));
        t.advance("ab界cdef".as_bytes());
        t.begin_word_selection(3, 0);
        assert_eq!(t.selection_text().as_deref(), Some("ab界cdef"));
        t.begin_line_selection(1, 1);
        assert_eq!(t.selection_text().as_deref(), Some("ab界cdef"));
    }

    #[test]
    fn block_selection_and_platform_clipboard_newlines() {
        let mut t = Terminal::new(Size::new(10, 3));
        t.advance("abcd\r\nefgh\r\nijkl".as_bytes());
        t.begin_block_selection(1, 0, Side::Left);
        t.update_selection(2, 2, Side::Right);
        let newline = if cfg!(windows) { "\r\n" } else { "\n" };
        assert_eq!(t.selection_text(), Some(["bc", "fg", "jk"].join(newline)));
        t.begin_line_selection(0, 0);
        t.update_selection(0, 1, Side::Right);
        assert_eq!(t.selection_text(), Some(["abcd", "efgh"].join(newline)));
    }

    #[test]
    fn word_selection_anchor_tracks_output_scrolling() {
        let mut t = Terminal::new(Size::new(10, 2));
        t.advance(b"one two\r\nsecond");
        t.begin_word_selection(1, 0);
        assert_eq!(t.selection_text().as_deref(), Some("one"));
        t.advance(b"\r\nthird");
        t.term
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(1));
        t.update_selection(5, 0, Side::Right);
        assert_eq!(t.selection_text().as_deref(), Some("one two"));
    }

    #[test]
    fn selecting_link_uses_its_full_visible_range() {
        let mut t = Terminal::new(Size::new(20, 2));
        t.advance(b"x\x1b]8;;https://example.test\x1b\\a b\x1b]8;;\x1b\\y");
        t.begin_word_selection(1, 0);
        t.update_selection(1, 0, Side::Left);
        assert_eq!(t.selection_text().as_deref(), Some("a b"));
    }

    #[test]
    fn osc8_links_follow_wrapped_cells_and_visible_scrollback() {
        let mut terminal = Terminal::new(Size::new(6, 3));
        let input = b"xx\x1b]8;;https://example.test/\x1b\\abcdEF\x1b]8;;\x1b\\";
        for byte in input {
            terminal.advance(std::slice::from_ref(byte));
        }
        let first = terminal.visible_link_at(2, 0).unwrap();
        assert_eq!(first.hyperlink.uri(), "https://example.test/");
        assert_eq!((first.start, first.end), (2, 7));
        assert_eq!(terminal.visible_link_at(1, 1), Some(first));
        assert!(terminal.visible_link_at(1, 0).is_none());
        assert!(terminal.visible_link_at(2, 1).is_none());
        assert!(terminal.visible_link_at(6, 0).is_none());

        terminal.advance(b"\r\n\r\n\r\n");
        terminal
            .term
            .scroll_display(alacritty_terminal::grid::Scroll::Top);
        let scrolled = terminal.visible_link_at(2, 0).unwrap();
        assert_eq!(scrolled.hyperlink.uri(), "https://example.test/");
        assert_eq!((scrolled.start, scrolled.end), (2, 7));
    }
}
