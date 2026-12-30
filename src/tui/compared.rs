//! Two albums compared, as `draudio compare` does (`docs/SPEC.md` §7, §9): whether they hold the
//! same audio, sample for sample, or for lossy files packet for packet. The report is the command
//! line's own lines, made by `compare_command::compared`, so the two can't say different things.

use std::cell::Cell;

use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::compare_command::Compared;

pub enum Outcome {
    Stay,
    Close,
}

pub struct CompareScreen {
    /// The albums, by their names in the library.
    pub a: String,
    pub b: String,
    /// The report, once it's done.
    pub result: Option<Compared>,
    /// Whether the report is shown as `-v` gives it, every stretch and each of A's files.
    pub whole: bool,
    /// The first row shown, of the report's lines as they wrap on the screen.
    pub scroll: usize,
    /// The furthest it scrolls, which only drawing it can say, since that's what wraps it.
    pub last: Cell<usize>,
}

impl CompareScreen {
    pub fn new(a: String, b: String) -> CompareScreen {
        CompareScreen {
            a,
            b,
            result: None,
            whole: false,
            scroll: 0,
            last: Cell::new(usize::MAX),
        }
    }

    /// The report's lines, as the command line prints them, with or without `-v`.
    pub fn lines(&self) -> &[String] {
        match &self.result {
            Some(result) if self.whole => &result.whole,
            Some(result) => &result.lines,
            None => &[],
        }
    }

    pub fn step(&mut self, by: isize) {
        let last = self.last.get();
        self.scroll = self.scroll.min(last).saturating_add_signed(by).min(last);
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'C') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Char('v') if self.result.is_some() => {
                self.whole = !self.whole;
            }
            _ => {}
        }
        Outcome::Stay
    }
}

/// What a comparison came to, in a line: its verdict, the line after the sides, or what stopped
/// it.
pub fn headline(compared: &Compared) -> String {
    if let Some(error) = &compared.error {
        return error.clone();
    }
    let mut after_sides = compared
        .lines
        .iter()
        .skip_while(|line| !line.is_empty())
        .skip(1);
    after_sides.next().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyModifiers;

    fn compared(lines: &[&str], whole: &[&str], error: Option<&str>) -> Compared {
        Compared {
            lines: lines.iter().map(|line| line.to_string()).collect(),
            whole: whole.iter().map(|line| line.to_string()).collect(),
            error: error.map(str::to_string),
            code: 0,
        }
    }

    #[test]
    fn its_headline_is_the_verdict_or_what_stopped_it() {
        let report = compared(
            &[
                "Decoding FLACs with flac 1.5.0",
                "A: one",
                "   1 file",
                "B: two",
                "   1 file",
                "",
                "Bit for bit: every file of A is a file of B",
                "    more",
            ],
            &[],
            None,
        );
        assert_eq!(
            headline(&report),
            "Bit for bit: every file of A is a file of B"
        );
        let stopped = compared(&["Decoding FLACs with flac 1.5.0"], &[], Some("it broke"));
        assert_eq!(headline(&stopped), "it broke");
    }

    #[test]
    fn v_shows_the_whole_report_and_the_scroll_stays_inside_what_was_drawn() {
        let press =
            |screen: &mut CompareScreen, code| screen.key(KeyEvent::new(code, KeyModifiers::NONE));
        let mut screen = CompareScreen::new("one".to_string(), "two".to_string());
        // Nothing to switch to while it's comparing.
        press(&mut screen, KeyCode::Char('v'));
        assert!(!screen.whole);
        screen.result = Some(compared(&["a", "b"], &["a", "b", "c", "d", "e"], None));
        press(&mut screen, KeyCode::Char('v'));
        assert!(screen.whole);
        screen.last.set(4);
        press(&mut screen, KeyCode::End);
        assert_eq!(screen.scroll, 4);
        press(&mut screen, KeyCode::Char('v'));
        assert_eq!(screen.lines().len(), 2);
        screen.last.set(1);
        press(&mut screen, KeyCode::Up);
        assert_eq!(screen.scroll, 0);
        assert!(matches!(press(&mut screen, KeyCode::Esc), Outcome::Close));
    }
}
