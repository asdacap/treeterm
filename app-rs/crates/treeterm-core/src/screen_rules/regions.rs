//! The part of a screen a rule looks at. Derived from herdr's `src/detect/manifest.rs`
//! (see `mod.rs`).

use super::Screen;

/// Where a rule looks. The screen regions are named after what Claude Code and Codex draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Region {
    WholeRecent,
    /// The terminal title (OSC 0/2).
    OscTitle,
    /// The progress state (OSC 9;4), which the emulator does not report: always empty.
    OscProgress,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    TopNonEmptyLines(usize),
    AfterLastHorizontalRule,
    PromptBoxBody,
    AbovePromptBox,
    LastNonEmptyAbovePromptBox,
    AfterLastPromptMarker,
    BeforeCurrentPromptMarker,
    WholeRecentWithoutCurrentPromptMarker,
    CurrentPromptBlockMarker,
    AfterCurrentPromptBlockMarker,
}

impl Region {
    pub(super) fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim();
        if let Some((name, count)) = spec.strip_suffix(')').and_then(|spec| spec.split_once('(')) {
            let count = count.parse().ok().filter(|count| *count > 0)?;
            return match name {
                "bottom_lines" => Some(Region::BottomLines(count)),
                "bottom_non_empty_lines" => Some(Region::BottomNonEmptyLines(count)),
                "top_non_empty_lines" => Some(Region::TopNonEmptyLines(count)),
                _ => None,
            };
        }
        match spec {
            "whole_recent" => Some(Region::WholeRecent),
            "osc_title" => Some(Region::OscTitle),
            "osc_progress" => Some(Region::OscProgress),
            "after_last_horizontal_rule" => Some(Region::AfterLastHorizontalRule),
            "prompt_box_body" => Some(Region::PromptBoxBody),
            "above_prompt_box" => Some(Region::AbovePromptBox),
            "last_non_empty_above_prompt_box" => Some(Region::LastNonEmptyAbovePromptBox),
            "after_last_prompt_marker" => Some(Region::AfterLastPromptMarker),
            "before_current_prompt_marker" => Some(Region::BeforeCurrentPromptMarker),
            "whole_recent_without_current_prompt_marker" => Some(Region::WholeRecentWithoutCurrentPromptMarker),
            "current_prompt_block_marker" => Some(Region::CurrentPromptBlockMarker),
            "after_current_prompt_block_marker" => Some(Region::AfterCurrentPromptBlockMarker),
            _ => None,
        }
    }

    pub(super) fn text<'a>(self, screen: Screen<'a>) -> &'a str {
        let lines = Lines::new(screen.text);
        match self {
            Region::WholeRecent => screen.text,
            Region::OscTitle => screen.title,
            Region::OscProgress => "",
            Region::BottomLines(count) => lines.from(lines.len().saturating_sub(count)),
            Region::BottomNonEmptyLines(count) => match lines.non_empty().rev().take(count).last() {
                Some(first) => lines.from(first),
                None => "",
            },
            Region::TopNonEmptyLines(count) => match lines.non_empty().take(count).last() {
                Some(last) => lines.to(last + 1),
                None => "",
            },
            Region::AfterLastHorizontalRule => match lines.rposition(is_horizontal_rule) {
                Some(rule) => lines.from(rule + 1),
                None => screen.text,
            },
            Region::PromptBoxBody => match lines.prompt_box_top() {
                Some(top) => lines.between(top + 1, lines.next_horizontal_rule(top + 1)),
                None => "",
            },
            Region::AbovePromptBox => lines.above_prompt_box(),
            Region::LastNonEmptyAbovePromptBox => {
                lines.above_prompt_box().lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("")
            }
            Region::AfterLastPromptMarker => match lines.rposition(is_prompt_marker) {
                Some(prompt) => lines.from(prompt + 1),
                None => screen.text,
            },
            Region::BeforeCurrentPromptMarker => match lines.current_prompt() {
                Some(prompt) => lines.to(prompt),
                None => screen.text,
            },
            Region::WholeRecentWithoutCurrentPromptMarker => match lines.current_prompt() {
                Some(_) => "",
                None => screen.text,
            },
            Region::CurrentPromptBlockMarker => match lines.current_prompt_block() {
                Some(block) => lines.lines[block],
                None => "",
            },
            Region::AfterCurrentPromptBlockMarker => match lines.current_prompt_block() {
                Some(block) => lines.from(block),
                None => "",
            },
        }
    }
}

struct Lines<'a> {
    text: &'a str,
    lines: Vec<&'a str>,
}

impl<'a> Lines<'a> {
    /// Split at `\n` alone, so a line's length is what it takes up in `text`.
    fn new(text: &'a str) -> Self {
        Self { text, lines: text.split('\n').collect() }
    }

    fn len(&self) -> usize {
        self.lines.len()
    }

    fn non_empty(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        (0..self.lines.len()).filter(|index| !self.lines[*index].trim().is_empty())
    }

    fn rposition(&self, matches: fn(&str) -> bool) -> Option<usize> {
        self.lines.iter().rposition(|line| matches(line))
    }

    /// Where line `index` starts; the end of the text for a line past the last.
    fn start(&self, index: usize) -> usize {
        let before: usize = self.lines.iter().take(index).map(|line| line.len() + 1).sum();
        before.min(self.text.len())
    }

    fn from(&self, index: usize) -> &'a str {
        &self.text[self.start(index)..]
    }

    fn to(&self, index: usize) -> &'a str {
        &self.text[..self.start(index)]
    }

    fn between(&self, from: usize, to: usize) -> &'a str {
        &self.text[self.start(from)..self.start(to)]
    }

    /// The top border of the box the prompt is typed in: the last horizontal rule but one.
    fn prompt_box_top(&self) -> Option<usize> {
        let bottom = self.rposition(is_horizontal_rule)?;
        self.lines[..bottom].iter().rposition(|line| is_horizontal_rule(line))
    }

    fn next_horizontal_rule(&self, from: usize) -> usize {
        self.lines[from..].iter().position(|line| is_horizontal_rule(line)).map_or(self.len(), |index| from + index)
    }

    fn above_prompt_box(&self) -> &'a str {
        match self.prompt_box_top() {
            Some(top) => self.to(top),
            None => self.text,
        }
    }

    /// Codex's prompt line, unless output below it makes it an old one.
    fn current_prompt(&self) -> Option<usize> {
        let prompt = self.rposition(is_prompt_marker)?;
        let stale = self.lines[prompt + 1..].iter().any(|line| is_block_marker(line));
        (!stale).then_some(prompt)
    }

    fn current_prompt_block(&self) -> Option<usize> {
        let prompt = self.current_prompt()?;
        self.lines[..prompt].iter().rposition(|line| is_block_marker(line))
    }
}

fn is_prompt_marker(line: &str) -> bool {
    line == "›" || line.starts_with("› ")
}

fn is_block_marker(line: &str) -> bool {
    line.starts_with(['•', '■', '✗', '✓'])
}

/// A line of `─`, which may end in a label (a session's name).
fn is_horizontal_rule(line: &str) -> bool {
    let line = line.trim();
    let rest = line.trim_start_matches('─');
    let dashes = line[..line.len() - rest.len()].chars().count();
    dashes > 0 && (rest.trim_start().is_empty() || dashes >= 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(spec: &str, text: &str) -> String {
        Region::parse(spec).unwrap_or_else(|| panic!("{spec}")).text(Screen { text, title: "the title" }).to_owned()
    }

    #[test]
    fn unknown_regions_do_not_parse() {
        for spec in ["", "nowhere", "bottom_lines", "bottom_lines(0)", "bottom_lines(x)", "side_lines(3)", "whole_recent(2)"] {
            assert_eq!(Region::parse(spec), None, "{spec:?}");
        }
        assert_eq!(Region::parse(" bottom_lines(3) "), Some(Region::BottomLines(3)));
    }

    #[test]
    fn the_whole_screen_the_title_and_line_counts() {
        let screen = "a\n\nb\nc\n\n";
        assert_eq!(text("whole_recent", screen), screen);
        assert_eq!(text("osc_title", screen), "the title");
        assert_eq!(text("osc_progress", screen), "");
        assert_eq!(text("bottom_lines(3)", screen), "c\n\n");
        assert_eq!(text("bottom_lines(99)", screen), screen);
        assert_eq!(text("bottom_non_empty_lines(2)", screen), "b\nc\n\n");
        assert_eq!(text("bottom_non_empty_lines(9)", screen), screen);
        assert_eq!(text("bottom_non_empty_lines(2)", "\n \n"), "");
        assert_eq!(text("top_non_empty_lines(2)", screen), "a\n\nb\n");
        assert_eq!(text("top_non_empty_lines(2)", "\n \n"), "");
    }

    #[test]
    fn the_prompt_box_is_what_the_last_two_rules_enclose() {
        let screen = "answer\n\n────── name ──\n❯ typed\n──────\n  ? for shortcuts";
        assert_eq!(text("prompt_box_body", screen), "❯ typed\n");
        assert_eq!(text("above_prompt_box", screen), "answer\n\n");
        assert_eq!(text("last_non_empty_above_prompt_box", screen), "answer");
        assert_eq!(text("after_last_horizontal_rule", screen), "  ? for shortcuts");
        for spec in ["above_prompt_box", "after_last_horizontal_rule"] {
            assert_eq!(text(spec, "no box"), "no box", "{spec}");
        }
        assert_eq!(text("prompt_box_body", "──\nno box"), "");
        assert_eq!(text("last_non_empty_above_prompt_box", " \n"), "");
        // One or two dashes before other text are no rule.
        assert_eq!(text("after_last_horizontal_rule", "── a list\nitem"), "── a list\nitem");
    }

    #[test]
    fn codex_prompts_and_blocks() {
        let current = "• one\ntext\n• two\n› typed\nhint";
        assert_eq!(text("after_last_prompt_marker", current), "hint");
        assert_eq!(text("before_current_prompt_marker", current), "• one\ntext\n• two\n");
        assert_eq!(text("whole_recent_without_current_prompt_marker", current), "");
        assert_eq!(text("current_prompt_block_marker", current), "• two");
        assert_eq!(text("after_current_prompt_block_marker", current), "• two\n› typed\nhint");
        // Output below the prompt makes it a sent one.
        let sent = "• one\n› sent\n✓ ran";
        assert_eq!(text("after_last_prompt_marker", sent), "✓ ran");
        assert_eq!(text("before_current_prompt_marker", sent), sent);
        assert_eq!(text("whole_recent_without_current_prompt_marker", sent), sent);
        assert_eq!(text("current_prompt_block_marker", sent), "");
        assert_eq!(text("after_current_prompt_block_marker", "› first"), "");
        assert_eq!(text("after_last_prompt_marker", "none"), "none");
    }
}
