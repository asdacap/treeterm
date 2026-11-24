//! A PTY's older output, folded into the terminal state it left.
//!
//! The output a PTY keeps verbatim is limited; what falls out of it is run through a terminal
//! emulator here, so that a client attaching later can be brought to the same state by
//! [`TerminalState::replay`]: the scrollback, the screen (and the one behind a full-screen
//! program), the cursor and the modes the program set.
//!
//! Not kept: scroll regions, character sets, colours changed by the program, hyperlinks.

use std::collections::BTreeMap;

use crate::pty_manager::BufferEvent;

/// Lines of scrollback kept.
const SCROLLBACK_LINES: usize = 10_000;
/// A control sequence longer than this (an image, a large clipboard write) is folded in
/// pieces.
pub const MAX_SEQUENCE: usize = 64 * 1024;
/// Replay is sent in pieces no larger than this.
const REPLAY_PIECE: usize = 256 * 1024;

/// Private modes the emulator does not track, which a program expects to stay as it set them:
/// autowrap, cursor blinking, reverse wraparound, application keypad, focus reporting,
/// alternate scroll, pixel mouse reports, bell urgency, colour scheme reports. Not among
/// them: synchronized updates (2026), which would hide everything until ended.
const KEPT_MODES: [u16; 9] = [7, 12, 45, 66, 1004, 1007, 1016, 1042, 2031];

/// What the program set that the emulator does not track.
#[derive(Default)]
struct Modes {
    /// By number, as last set (`true`) or reset.
    private: BTreeMap<u16, bool>,
    /// DECSCUSR.
    cursor_style: Option<u16>,
    title: Vec<u8>,
}

impl vt100::Callbacks for Modes {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = title.to_vec();
    }

    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        action: char,
    ) {
        let numbers = params.iter().filter_map(|param| param.first().copied());
        match (first, second, action) {
            (Some(b'?'), None, 'h' | 'l') => {
                for mode in numbers.filter(|mode| KEPT_MODES.contains(mode)) {
                    self.private.insert(mode, action == 'h');
                }
            }
            (Some(b' '), None, 'q') => self.cursor_style = Some(numbers.last().unwrap_or(0)),
            // DECSTR, a soft reset.
            (Some(b'!'), None, 'p') => *self = Self { title: std::mem::take(&mut self.title), ..Self::default() },
            _ => {}
        }
    }
}

impl Modes {
    fn write(&self, out: &mut Vec<u8>) {
        for (mode, set) in &self.private {
            out.extend(format!("\x1b[?{mode}{}", if *set { 'h' } else { 'l' }).bytes());
        }
        if let Some(style) = self.cursor_style {
            out.extend(format!("\x1b[{style} q").bytes());
        }
        if !self.title.is_empty() {
            out.extend(b"\x1b]2;");
            out.extend(&self.title);
            out.push(0x07);
        }
    }
}

pub struct TerminalState {
    parser: vt100::Parser<Modes>,
}

impl TerminalState {
    pub fn new(rows: u16, cols: u16) -> Self {
        Self { parser: vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK_LINES, Modes::default()) }
    }

    pub fn set_size(&mut self, rows: u16, cols: u16) {
        self.parser.screen_mut().set_size(rows, cols);
    }

    /// Fold `output` up to its last complete control sequence or character; the rest, which
    /// the output after it completes, is returned.
    pub fn fold(&mut self, output: &[u8]) -> Vec<u8> {
        let (complete, rest) = output.split_at(complete_len(output));
        self.fold_all(complete);
        rest.to_vec()
    }

    /// Fold `output` as it is, incomplete or not.
    pub fn fold_all(&mut self, output: &[u8]) {
        let mut rest = output;
        // RIS resets the emulator, but not what it does not track.
        while let Some(at) = rest.windows(2).position(|pair| pair == b"\x1bc") {
            let (before, after) = rest.split_at(at + 2);
            self.parser.process(before);
            *self.parser.callbacks_mut() = Modes::default();
            rest = after;
        }
        self.parser.process(rest);
    }

    /// Fold what [`Self::replay`] returned.
    pub fn restore(&mut self, events: &[BufferEvent]) {
        for event in events {
            match event {
                BufferEvent::Data(data) => self.fold_all(data),
                BufferEvent::Resize { cols, rows } => self.set_size(*rows, *cols),
            }
        }
    }

    /// What brings a fresh terminal to this state: its size, then the output to put there.
    pub fn replay(&mut self) -> Vec<BufferEvent> {
        let (rows, cols) = self.parser.screen().size();
        let mut out = Vec::new();
        if self.parser.screen().alternate_screen() {
            let program = self.parser.screen().contents_formatted();
            // Mode 47 shows the other screen and changes neither.
            self.parser.process(b"\x1b[?47l");
            self.write_main_screen(&mut out);
            self.parser.process(b"\x1b[?47h");
            // As programs enter it: the cursor is saved for when they leave.
            out.extend(b"\x1b[?1049h");
            out.extend(program);
        } else {
            self.write_main_screen(&mut out);
        }
        out.extend(self.parser.screen().input_mode_formatted());
        self.parser.callbacks().write(&mut out);

        let size = BufferEvent::Resize { cols, rows };
        std::iter::once(size).chain(out.chunks(REPLAY_PIECE).map(|piece| BufferEvent::Data(piece.to_vec()))).collect()
    }

    /// The scrollback and the screen, which is the main one now.
    fn write_main_screen(&mut self, out: &mut Vec<u8>) {
        let screen = self.parser.screen_mut();
        let (rows, cols) = screen.size();
        screen.set_scrollback(usize::MAX);
        let lines = screen.scrollback();
        let mut left = lines;
        while left > 0 {
            screen.set_scrollback(left);
            let page = left.min(usize::from(rows));
            for (row, text) in screen.rows_formatted(0, cols).take(page).enumerate() {
                out.extend(text);
                out.extend(b"\x1b[m");
                // A wrapped line goes on in the next one.
                let row = u16::try_from(row).expect("a page has at most `rows` lines");
                if !screen.row_wrapped(row) {
                    out.extend(b"\r\n");
                }
            }
            left -= page;
        }
        if lines > 0 {
            // Off the screen with the last of them.
            out.extend(b"\r\n".repeat(usize::from(rows) - 1));
        }
        screen.set_scrollback(0);
        out.extend(screen.contents_formatted());
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Ground,
    /// Within a character, this many bytes to go.
    Character(u8),
    Escape,
    EscapeIntermediate,
    Csi,
    /// An OSC (which BEL ends too), DCS, APC, PM or SOS string.
    Text { osc: bool },
    TextEscape,
}

impl Scan {
    fn next(self, byte: u8) -> Self {
        match (self, byte) {
            (Scan::Character(left), 0x80..=0xbf) => match left {
                0 | 1 => Scan::Ground,
                _ => Scan::Character(left - 1),
            },
            (Scan::Text { osc: true }, 0x07) | (Scan::Text { .. } | Scan::Csi, 0x18 | 0x1a) => Scan::Ground,
            (Scan::Text { .. }, 0x1b) => Scan::TextEscape,
            (Scan::Text { .. }, _) => self,
            (Scan::TextEscape, b'\\') => Scan::Ground,
            (_, 0x1b) => Scan::Escape,
            (Scan::Escape | Scan::TextEscape, b'[') => Scan::Csi,
            (Scan::Escape | Scan::TextEscape, b']') => Scan::Text { osc: true },
            (Scan::Escape | Scan::TextEscape, b'P' | b'X' | b'^' | b'_') => Scan::Text { osc: false },
            (Scan::Escape | Scan::TextEscape | Scan::EscapeIntermediate, 0x20..=0x2f) => Scan::EscapeIntermediate,
            (Scan::Escape | Scan::TextEscape | Scan::EscapeIntermediate, _) => Scan::Ground,
            (Scan::Csi, 0x40..=0x7e) => Scan::Ground,
            (Scan::Csi, _) => Scan::Csi,
            (Scan::Ground | Scan::Character(_), 0xc2..=0xdf) => Scan::Character(1),
            (Scan::Ground | Scan::Character(_), 0xe0..=0xef) => Scan::Character(2),
            (Scan::Ground | Scan::Character(_), 0xf0..=0xf4) => Scan::Character(3),
            (Scan::Ground | Scan::Character(_), _) => Scan::Ground,
        }
    }
}

/// How much of `output`, which begins between sequences, is complete.
fn complete_len(output: &[u8]) -> usize {
    let mut scan = Scan::Ground;
    let mut complete = 0;
    for (at, byte) in output.iter().enumerate() {
        scan = scan.next(*byte);
        if scan == Scan::Ground {
            complete = at + 1;
        }
    }
    complete
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(output: &[u8]) -> TerminalState {
        let mut state = TerminalState::new(4, 10);
        state.fold_all(output);
        state
    }

    fn replayed(events: &[BufferEvent]) -> String {
        let data = events.iter().filter_map(|event| match event {
            BufferEvent::Data(data) => Some(String::from_utf8_lossy(data).into_owned()),
            BufferEvent::Resize { .. } => None,
        });
        data.collect()
    }

    /// A terminal brought to `state` by its replay.
    fn copy(state: &mut TerminalState) -> TerminalState {
        let mut copy = TerminalState::new(1, 1);
        copy.restore(&state.replay());
        copy
    }

    fn scrollback(state: &mut TerminalState) -> Vec<String> {
        let screen = state.parser.screen_mut();
        screen.set_scrollback(usize::MAX);
        let mut lines = Vec::new();
        for offset in (1..=screen.scrollback()).rev() {
            screen.set_scrollback(offset);
            lines.push(screen.rows(0, 10).next().unwrap());
        }
        screen.set_scrollback(0);
        lines
    }

    #[test]
    fn the_size_comes_first() {
        let events = state(b"hi").replay();
        assert!(matches!(events[0], BufferEvent::Resize { cols: 10, rows: 4 }));
        assert!(replayed(&events).contains("hi"));
    }

    #[test]
    fn scrollback_and_screen_survive() {
        let mut output = Vec::new();
        for line in 0..50 {
            output.extend(format!("\x1b[3{}mline {line}\x1b[m\r\n", line % 8).bytes());
        }
        output.extend(b"prompt");
        let mut original = state(&output);
        let mut copy = copy(&mut original);
        let lines = scrollback(&mut original);
        assert_eq!(lines.first().map(String::as_str), Some("line 0"));
        assert_eq!(lines.len(), 47);
        assert_eq!(scrollback(&mut copy), lines);
        assert_eq!(copy.parser.screen().contents_formatted(), original.parser.screen().contents_formatted());
        // Once more, as a handed over daemon hands over again.
        let again = self::copy(&mut copy).parser.screen().contents_formatted();
        assert_eq!(again, original.parser.screen().contents_formatted());
    }

    #[test]
    fn a_wrapped_line_stays_one_line() {
        let mut original = state(b"0123456789abcdef\r\n1\r\n2\r\n3\r\n4\r\n5");
        let mut copy = copy(&mut original);
        assert_eq!(scrollback(&mut copy), ["0123456789", "abcdef", "1"]);
        copy.parser.screen_mut().set_scrollback(3);
        assert!(copy.parser.screen().row_wrapped(0));
    }

    #[test]
    fn a_full_screen_program_keeps_the_screen_behind_it() {
        let mut original = state(b"1\r\n2\r\n3\r\n4\r\n5\r\nshell\x1b[?1049h\x1b[2;3Hprogram");
        let mut copy = copy(&mut original);
        assert!(copy.parser.screen().alternate_screen());
        assert!(original.parser.screen().alternate_screen(), "left as it was");
        assert_eq!(copy.parser.screen().contents(), "\n  program");
        assert_eq!(copy.parser.screen().cursor_position(), original.parser.screen().cursor_position());
        for state in [&mut original, &mut copy] {
            state.fold_all(b"\x1b[?1049l");
            assert_eq!(state.parser.screen().contents(), "3\n4\n5\nshell");
            assert_eq!(state.parser.screen().cursor_position(), (3, 5));
            assert_eq!(scrollback(state), ["1", "2"]);
        }
    }

    #[test]
    fn modes_cursor_style_and_title_survive() {
        let mut original =
            state(b"\x1b[?1004;2004h\x1b[?7l\x1b[?2026h\x1b[4 q\x1b]0;first\x07\x1b]2;the title\x1b\\\x1b[?1h");
        let mut copy = copy(&mut original);
        for replay in [replayed(&original.replay()), replayed(&copy.replay())] {
            for expected in ["\x1b[?1004h", "\x1b[?7l", "\x1b[?2004h", "\x1b[?1h", "\x1b[4 q", "\x1b]2;the title\x07"] {
                assert!(replay.contains(expected), "{expected:?} in {replay:?}");
            }
            assert!(!replay.contains("2026"), "{replay:?}");
        }
        // Reset by the program.
        original.fold_all(b"\x1b[?1004l\x1b[ q");
        let replay = replayed(&original.replay());
        assert!(replay.contains("\x1b[?1004l") && replay.contains("\x1b[0 q"), "{replay:?}");
        original.fold_all(b"\x1b[!p");
        let replay = replayed(&original.replay());
        assert!(!replay.contains("1004") && replay.contains("the title"), "{replay:?}");
        original.fold_all(b"\x1b[?1004hx\x1bcy");
        let replay = replayed(&original.replay());
        assert!(!replay.contains("1004") && !replay.contains("title"), "{replay:?}");
    }

    #[test]
    fn a_large_replay_comes_in_pieces() {
        let mut state = TerminalState::new(50, 200);
        for line in 0..9_000 {
            state.fold_all(format!("{line:0>180}\r\n").as_bytes());
        }
        let events = state.replay();
        assert!(events.len() > 4, "{}", events.len());
        for event in &events {
            if let BufferEvent::Data(data) = event {
                assert!(data.len() <= REPLAY_PIECE);
            }
        }
        let mut copy = TerminalState::new(1, 1);
        copy.restore(&events);
        assert_eq!(copy.parser.screen().contents(), state.parser.screen().contents());
    }

    #[test]
    fn only_complete_sequences_and_characters_are_folded() {
        let cases: [(&[u8], &[u8]); 16] = [
            (b"", b""),
            (b"text", b""),
            (b"text\x1b", b"\x1b"),
            (b"a\x1b[38;2", b"\x1b[38;2"),
            (b"a\x1b[38;2m", b""),
            (b"a\x1b[3\x1b[1", b"\x1b[3\x1b[1"),
            (b"a\x1b(", b"\x1b("),
            (b"a\x1b(0b", b""),
            (b"a\x1b]0;title", b"\x1b]0;title"),
            (b"a\x1b]0;title\x07", b""),
            (b"a\x1b]0;title\x1b", b"\x1b]0;title\x1b"),
            (b"a\x1b]0;title\x1b\\b", b""),
            (b"a\x1bPq\x07#", b"\x1bPq\x07#"),
            (b"a\x1b]0;cut\x18b", b""),
            ("é✓".as_bytes(), b""),
            (&"✓🎉".as_bytes()[..5], &"🎉".as_bytes()[..2]),
        ];
        for (output, rest) in cases {
            assert_eq!(TerminalState::new(4, 10).fold(output), rest, "{output:?}");
        }
        // A character cut short by another.
        assert_eq!(complete_len(b"\xe2\x9cx"), 3);
        // A string cut short by a sequence.
        assert_eq!(complete_len(b"\x1b]0;t\x1b[1m"), 9);
    }

    #[test]
    fn a_terminal_resized_meanwhile_replays_at_its_size() {
        let mut state = state(b"1\r\n2\r\n3\r\n4\r\n5");
        state.set_size(8, 20);
        let mut copy = copy(&mut state);
        assert_eq!(copy.parser.screen().size(), (8, 20));
        assert_eq!(copy.parser.screen().contents(), state.parser.screen().contents());
        copy.set_size(2, 2);
        assert_eq!(copy.parser.screen().size(), (2, 2));
    }
}
